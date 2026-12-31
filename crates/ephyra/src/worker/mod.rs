// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! A driver for a worker process: a property against a program in another language is
//! one [`Worker::spawn`] plus one [`Worker::call`] per input. Needs the `worker` feature;
//! Linux only for now.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use ephyra::{gens, worker::{Env, Restart, Worker, WorkerSpec}, Config};
//!
//! let spec = WorkerSpec::new("python3")
//!     .args(["-P", "worker.py"])
//!     .cwd("harness")
//!     .env(Env::clear().pass(["LANG"]).set("PYTHONPATH", "../src"))
//!     .timeout(Duration::from_secs(10))
//!     .restart(Restart::AfterWorkerFailure);
//! let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
//! ephyra::check(&Config::default(), gens::vec(gens::int(0u8..=9)), move |digits| {
//!     let sum: u32 = worker.call(&digits).unwrap_or_else(|f| f.fail());
//!     assert_eq!(sum, digits.iter().map(|&d| u32::from(d)).sum::<u32>());
//! })
//! .assert_passed();
//! ```
//!
//! # The protocol: JSON lines
//!
//! One request per line on the worker's stdin, one reply per line on its stdout, one at a
//! time:
//!
//! ```text
//! -> {"id":1,"seed":1311768467294899695,"deadline_ms":10000,"input":[3,4]}
//! <- {"id":1,"output":7}
//! ```
//!
//! - `id` increases with every request, and the reply must echo it, so a worker that
//!   lost track cannot answer the wrong input.
//! - `seed` is FNV-1a 64 over the input in canonical JSON (object keys sorted, at every
//!   depth; see [`seed_of`]): randomness the worker draws from it is a function of the
//!   input, the same in replay and in shrinking. Inputs must serialize
//!   deterministically: a `HashMap` is fine, since its keys are sorted, but a `HashSet`
//!   serializes as an array in hash order, which no sorting can fix; use a `BTreeSet`.
//! - `deadline_ms` is the call's time limit, for a worker that wants to dump a traceback
//!   before it is killed.
//! - Other keys of a reply are ignored; the key `ephyra` is reserved.
//! - A reply line is read up to [`WorkerSpec::max_message`] bytes and no further.
//!
//! # What a failure says
//!
//! A call fails with a [`WorkerFailure`] when the worker dies while the request is in
//! flight ([`Crashed`](FailureKind::Crashed), with its exit code or signal), does not
//! reply in time ([`TimedOut`](FailureKind::TimedOut)), breaks the protocol
//! ([`Protocol`](FailureKind::Protocol)), or cannot start
//! ([`Spawn`](FailureKind::Spawn)). It carries the escaped tail of the worker's stderr
//! and how many requests the worker had answered. [`WorkerFailure::fail`] makes it the
//! property's failure, from a panic site of its own for each kind and common signal, so
//! the kinds are distinct failures that do not shrink into one another.
//!
//! Whatever the worker writes to stderr ends up in the failure message, and so in the
//! report, its JSON and any log of it: treat it as persisted.
//!
//! A worker that dies *between* requests (after its reply, before the next request),
//! writes output nobody asked for or closes its stdout is not blamed on the next input:
//! the next call notes it in [`Worker::warnings`], starts a fresh worker and sends the
//! request there. When that comes too late to see before the next request is written,
//! the request fails on the old worker; so a crash, or a protocol error other than a
//! reply to the request itself (a line with its id but no output), on a worker that had
//! answered requests before is not reported at once: the same input goes once more to
//! a fresh worker, and only a failure there is reported. If the fresh worker
//! answers, the first failure is a warning, and the call succeeds. The cost: a crash
//! that needs the requests before it (a leak, a corrupted state) is a warning, not a
//! failure. If the fresh worker fails differently, that is reported, and the first
//! failure is a warning.
//!
//! A worker that closes its stdout, or its stdin before reading the whole request, can
//! no longer reply: it has a second to exit (a crash) before it is a protocol error.
//!
//! # Processes
//!
//! - The worker runs in a process group of its own, with an explicit working directory,
//!   and an environment that is **cleared** by default: only `PATH`, and what the spec
//!   passes or sets, reach it ([`Env`]).
//! - On a crash, a timeout, a protocol error or a stop, the driver kills the worker's
//!   whole process group, grandchildren included. It signals only the group of a child
//!   it spawned and has not reaped: it sees the exit without reaping
//!   (`waitid(WNOWAIT)`), kills the group, then reaps, all on the thread that called,
//!   so the group id cannot have been reused.
//! - The worker gets `SIGKILL` when the thread that spawned it exits (Linux's
//!   parent-death signal), so a killed test run does not leave hung workers. A `Worker`
//!   must therefore not outlive the thread that started it (or, after a restart, the
//!   thread that made the call that restarted it); under `cargo test` it does not.
//! - Each live worker is recorded under [`WorkerSpec::state_dir`]. A later
//!   [`Worker::spawn`] reports, in [`Worker::leftovers`] and on stderr, a recorded worker
//!   that outlived the process that started it. Leftovers are never signalled.
//! - The worker's stderr is read while a call or a stop is in progress; a worker that
//!   writes more than a pipe's worth (64 KiB) between calls waits until the next one.
//! - A write to a worker that died raises `SIGPIPE`; Rust ignores it by default, and
//!   [`Worker::spawn`] refuses to start a worker in a process where it is not ignored or
//!   handled.

mod failure;
#[cfg(feature = "coverage-model")]
mod java;
mod leftover;
mod node;
#[allow(unsafe_code)]
mod sys;

use std::{
    ffi::{
        OsStr,
        OsString,
    },
    io::{
        self,
        Read,
        Write,
    },
    os::{
        fd::AsRawFd,
        unix::process::CommandExt,
    },
    path::{
        Path,
        PathBuf,
    },
    process::{
        Child,
        ChildStderr,
        ChildStdin,
        ChildStdout,
        Command,
        Stdio,
    },
    sync::{
        Arc,
        Mutex,
    },
    time::{
        Duration,
        Instant,
    },
};

#[cfg(feature = "coverage-model")]
pub use java::Java;
pub use {
    failure::{
        Exit,
        FailureKind,
        Tail,
        WorkerFailure,
        escape,
    },
    leftover::Leftover,
};
use {
    serde::{
        Serialize,
        de::DeserializeOwned,
    },
    serde_json::Value,
};

/// How often a call that waits checks whether the worker exited, when its stdout does
/// not say so (a grandchild may hold it open).
const TICK: Duration = Duration::from_millis(5);

/// How long the driver waits for a killed worker to be reapable before it gives up on it.
const REAP_BOUND: Duration = Duration::from_secs(5);

/// How long a call waits for the worker's exit to show once no reply can come: its stdin
/// closed under the request, or its stdout closed.
const EXIT_WAIT: Duration = Duration::from_secs(1);

/// The environment of a worker: cleared (the default) or inherited, then the variables
/// passed through from this process, the ones set, and the ones removed, in that order.
#[derive(Clone, Debug)]
pub struct Env {
    inherit: bool,
    pass: Vec<OsString>,
    set: Vec<(OsString, OsString)>,
    remove: Vec<OsString>,
}

impl Env {
    /// Start from an empty environment, plus this process's `PATH`. The default: keeps
    /// cloud and CI credentials out of a fuzzed program, and so out of its stderr.
    pub fn clear() -> Self {
        Env { inherit: false, pass: vec!["PATH".into()], set: Vec::new(), remove: Vec::new() }
    }

    /// Start from this process's whole environment.
    pub fn inherit() -> Self {
        Env { inherit: true, pass: Vec::new(), set: Vec::new(), remove: Vec::new() }
    }

    /// Pass these variables through from this process, those that are set.
    pub fn pass<K: Into<OsString>>(mut self, keys: impl IntoIterator<Item = K>) -> Self {
        self.pass.extend(keys.into_iter().map(Into::into));
        self
    }

    /// Set `key` to `value`.
    pub fn set(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.set.push((key.into(), value.into()));
        self
    }

    /// Remove these variables (after passing and setting).
    pub fn remove<K: Into<OsString>>(mut self, keys: impl IntoIterator<Item = K>) -> Self {
        self.remove.extend(keys.into_iter().map(Into::into));
        self
    }

    /// The variables the worker gets, given this process's environment.
    pub fn resolve(
        &self,
        parent: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let parent: Vec<_> = parent.into_iter().collect();
        let mut out: Vec<(OsString, OsString)> =
            if self.inherit { parent.clone() } else { Vec::new() };
        let mut put = |key: &OsStr, value: &OsStr| {
            out.retain(|(k, _)| k != key);
            out.push((key.to_owned(), value.to_owned()));
        };
        for key in &self.pass {
            if let Some((_, value)) = parent.iter().find(|(k, _)| k == key) {
                put(key, value);
            }
        }
        for (key, value) in &self.set {
            put(key, value);
        }
        out.retain(|(k, _)| !self.remove.contains(k));
        out
    }
}

impl Default for Env {
    fn default() -> Self {
        Env::clear()
    }
}

/// When the driver replaces a worker with a fresh one. A worker that failed is always
/// replaced, at the next call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Restart {
    /// Only after a worker failure (the default). A failed assertion on a reply happens
    /// after [`Worker::call`] returned, so it keeps the warm worker; call
    /// [`Worker::recycle`] when a property wants a fresh one.
    #[default]
    AfterWorkerFailure,
    /// Also after every `n` requests answered, for slow leaks. `EveryN(0)` is
    /// `EveryN(1)`.
    EveryN(u64),
    /// Before every request: full isolation, at the cost of a start (and a stop) per
    /// input. A worker that does not exit when its stdin closes costs the
    /// [grace](WorkerSpec::grace) period at each stop.
    EveryCase,
}

/// How to start a worker, and its limits.
#[derive(Clone, Debug)]
pub struct WorkerSpec {
    program: PathBuf,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: Env,
    timeout: Duration,
    startup_timeout: Duration,
    grace: Duration,
    restart: Restart,
    stderr_tail: usize,
    max_message: usize,
    state_dir: Option<PathBuf>,
    source_roots: Vec<PathBuf>,
    #[cfg(feature = "coverage")]
    llvm_binary: Option<PathBuf>,
    /// The worker is `node` running the relay (`WorkerSpec::node`).
    node: bool,
    /// A JVM worker under the JaCoCo agent ([`WorkerSpec::java`]).
    #[cfg(feature = "coverage-model")]
    java: Option<Arc<Java>>,
    /// The worker is a JVM: the JVM option variables are dropped from its environment
    /// unless set explicitly.
    #[cfg(feature = "coverage-model")]
    jvm: bool,
}

impl WorkerSpec {
    /// Run `program`: a name looked up in `PATH`, or a path. A relative path with a
    /// directory part is taken relative to the worker's working directory: [`cwd`](Self::cwd),
    /// or this process's working directory at spawn when none is set. Relative paths
    /// (`cwd`, [`state_dir`](Self::state_dir)) are resolved against this process's
    /// working directory when the worker is spawned, and stay so after it changes.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        WorkerSpec {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Env::clear(),
            timeout: Duration::from_secs(10),
            startup_timeout: Duration::from_secs(60),
            grace: Duration::from_secs(2),
            restart: Restart::AfterWorkerFailure,
            stderr_tail: 4096,
            max_message: 1 << 20,
            state_dir: Some(PathBuf::from(".ephyra/workers")),
            source_roots: Vec::new(),
            #[cfg(feature = "coverage")]
            llvm_binary: None,
            node: false,
            #[cfg(feature = "coverage-model")]
            java: None,
            #[cfg(feature = "coverage-model")]
            jvm: false,
        }
    }

    /// A Node.js worker: `node`, from `PATH`, imports `module` (a CommonJS or ES module,
    /// a path relative to the worker's working directory) and calls the function it
    /// exports (`module.exports`, `export default`, or a `handle` method of either)
    /// with each input, and the request (`id`, `seed`, `deadline_ms`) as its second
    /// argument; what it returns, or resolves to, is the output. A thrown exception
    /// becomes the output `{"exception": name, "message": text}`, and so does an output
    /// JSON cannot carry (a `BigInt`, NaN, a function, a cycle). Lone UTF-16
    /// surrogates in it read as U+FFFD. What the module writes to stdout goes to
    /// stderr. [`args`](Self::args) reach the module in `process.argv`, from index 2.
    ///
    /// With the `coverage-model` feature, [`Worker::coverage_source`] reports the
    /// lines each request ran, with block counts (`coverage source: node (block
    /// counts)`): V8's precise coverage, taken before and after every request over the
    /// DevTools protocol through the worker's own stdin and stdout, so no port is
    /// opened; V8's ranges are mapped to lines here, a line taking the count of the
    /// innermost range around its first character (after any closing brackets).
    /// Covered: scripts with a `file:` URL outside `node_modules`, the functions in
    /// them, named by their file's path below the worker's working directory
    /// (`lib::parse::classify`); a closure's lines count as the function's around it,
    /// and what runs outside a request (a module's body at load, a timer firing
    /// between requests) is no input's: the relay takes coverage in the same turn as it
    /// calls the function and as it returns. What runs while an `async` function
    /// awaits counts as its input's. Work an input leaves running that holds up the
    /// next request's coverage costs that worker, not the next input (once it holds up
    /// the request itself, it is that request's). Coverage costs about a millisecond a
    /// request.
    ///
    /// Options for `node` itself go in `NODE_OPTIONS` ([`Env::set`]); the default
    /// [`Env::clear`] passes none from this process. The worker refuses to start when
    /// the inspector listens on a port (`--inspect`). A Node worker takes no
    /// `llvm_coverage` (feature `coverage`): [`Worker::spawn`] refuses the two together.
    pub fn node(module: impl Into<PathBuf>) -> Self {
        let module = module.into();
        let mut spec = WorkerSpec::new("node").args([
            OsStr::new("-e"),
            OsStr::new(node::RELAY),
            OsStr::new("--"),
            module.as_os_str(),
        ]);
        spec.node = true;
        spec
    }

    /// Append arguments.
    pub fn args<A: Into<OsString>>(mut self, args: impl IntoIterator<Item = A>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// The worker's working directory. Default: this process's.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// The worker's environment. Default: [`Env::clear`].
    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// How long a call waits for its reply. Default 10 s.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Extra time for the first call to a freshly started worker, which includes its
    /// start. Default 60 s.
    pub fn startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    /// How long a stop waits, after closing the worker's stdin, for it to exit by itself
    /// (to flush coverage, say) before it is killed. Default 2 s.
    pub fn grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// When to replace the worker. Default [`Restart::AfterWorkerFailure`].
    pub fn restart(mut self, restart: Restart) -> Self {
        self.restart = restart;
        self
    }

    /// How many bytes of the end of the worker's stderr a failure keeps. Default 4096.
    pub fn stderr_tail(mut self, bytes: usize) -> Self {
        self.stderr_tail = bytes;
        self
    }

    /// The longest reply line read, in bytes; a longer one is a protocol error. Default
    /// 1 MiB.
    pub fn max_message(mut self, bytes: usize) -> Self {
        self.max_message = bytes.max(1);
        self
    }

    /// Where live workers are recorded, for the leftover report; `None` records nothing.
    /// Default `.ephyra/workers`, relative to this process's working directory. A
    /// relative directory is refused if a link sits in its path; an absolute one is used
    /// as given, links and all, so it must be private to this user (not a shared `/tmp`
    /// path).
    pub fn state_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.state_dir = dir;
        self
    }

    /// Directories whose files the coverage grid may show the contents of, for the
    /// files the worker's coverage names. Default none: the grid shows file names
    /// without contents, since a worker could name any file (the repository's `.env`,
    /// say). A file is read only when its path lies below one of these, no component
    /// below the root starts with a dot (`.git`, `.env`, `..`; a lone `.` is dropped
    /// first, as paths do), no component is a link (each is opened without following
    /// links), it is a regular file, it is at most 2 MB and it is UTF-8.
    /// A relative root is resolved against this process's working directory at spawn,
    /// and a root matches the worker's file names both as given and with its own links
    /// resolved; a relative file name from the worker is resolved against the worker's
    /// working directory.
    pub fn source_roots<P: Into<PathBuf>>(mut self, roots: impl IntoIterator<Item = P>) -> Self {
        self.source_roots.extend(roots.into_iter().map(Into::into));
        self
    }

    /// Read the worker's coverage from its own LLVM counters, in continuous mode:
    /// [`Worker::coverage_source`] then reports the regions each input ran, with
    /// counts, and the worker runs no ephyra code. `binary` is the instrumented
    /// program the worker runs (the program itself, or what it `exec`s, so the
    /// process keeps its pid); its coverage mapping and names are read from it.
    /// It is found as the program is: a relative path with a directory part
    /// from the worker's [working directory](Self::cwd), a bare name on `PATH`.
    /// Needs the `coverage` feature.
    ///
    /// Build the binary with `-C instrument-coverage -C
    /// llvm-args=-runtime-counter-relocation` (rustc), or `-fprofile-instr-generate
    /// -fcoverage-mapping -mllvm -runtime-counter-relocation` (clang; not tried by
    /// ephyra's tests). Its raw profile must be version 10 (LLVM 19 to 22) or 11
    /// (LLVM 23); another version is refused, with a warning in the report, and
    /// every input's coverage is then missing.
    ///
    /// Each worker process writes its counters to `w-<pid>.profraw` in a fresh
    /// directory under the system's temporary directory (`LLVM_PROFILE_FILE` is set
    /// to it, over any value the [environment](Self::env) gives). A process's file
    /// is deleted when the next process starts, and the directory when the
    /// [`Worker`] is dropped. Only the counters of the functions the run selects
    /// (`Config::coverage.filter`) are read for each input, so a narrow filter
    /// keeps a large binary cheap.
    ///
    /// What a process runs before its first request is the run's, not an input's,
    /// whenever it starts: each process's counters are read once it waits for its
    /// first request. After a reply, the counters are read once the process is
    /// blocked reading its next request (Linux's `/proc/<pid>/syscall` shows it),
    /// so what it runs after the reply is the input's. A crashing input keeps what
    /// it ran: the counters are in the file. What a request that the worker retries
    /// on a fresh process ran on the first is the run's. Threads of the worker that
    /// run between requests are credited to the run; a worker that forks shares its
    /// counters with its children. A worker whose main thread waits for requests
    /// other than in a read of its stdin or a poll (a JVM, a thread parked on a
    /// futex) is never seen idle: the first two processes are each waited for up to
    /// the startup timeout (at least 2 s, at most 10 minutes), then no process is
    /// waited for, with a warning. A process is waited for to write its profile up to
    /// the startup timeout (at most 60 s); once two in a row wrote none, 1 s only for
    /// a process not yet running `binary` itself (a wrapper).
    #[cfg(feature = "coverage")]
    pub fn llvm_coverage(mut self, binary: impl Into<PathBuf>) -> Self {
        self.llvm_binary = Some(binary.into());
        self
    }
}

/// Counts of what a [`Worker`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerStats {
    /// Worker processes started.
    pub spawns: u64,
    /// Requests answered.
    pub answered: u64,
    /// Calls that failed.
    pub failures: u64,
    /// Requests during which the worker died, whether or not the call failed for it
    /// (a fresh worker may have answered the request again).
    pub crashes: u64,
    /// Requests the worker did not answer in time.
    pub timeouts: u64,
    /// Notes in [`Worker::warnings`]: workers found dead, talking out of turn or with
    /// stdout closed between requests; crashes and protocol errors not blamed on the
    /// input in flight, or that a fresh worker then failed differently on; and stops
    /// that were not clean.
    pub between_requests: u64,
}

/// How a stopped worker ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped {
    /// Its exit.
    pub exit: Exit,
    /// It did not exit within the [grace](WorkerSpec::grace) period after its stdin was
    /// closed, and was killed.
    pub killed: bool,
}

/// A worker process and its pipes, started lazily and replaced after a failure. See the
/// [module documentation](self).
pub struct Worker {
    spec: WorkerSpec,
    live: Option<Live>,
    next_id: u64,
    /// Shared with the [`observer`](Worker::observer).
    stats: Arc<Mutex<WorkerStats>>,
    /// The coverage the worker reports, shared with its
    /// [`coverage_source`](Worker::coverage_source).
    #[cfg(feature = "coverage-model")]
    coverage: Arc<crate::coverage::wire::WireCoverage>,
    /// The worker's own LLVM counters, when the spec asked for them.
    #[cfg(feature = "coverage")]
    llvm: Option<Arc<crate::coverage::llvm_child::LlvmChild>>,
    /// A Java worker's probe -> line table, which turns its replies into the wire
    /// format.
    #[cfg(feature = "coverage-model")]
    java: Option<Arc<crate::coverage::jacoco::ProbeTable>>,
    warnings: Vec<String>,
    leftovers: Vec<Leftover>,
    /// For a state directory given relative, the working directory at spawn: the
    /// components below it are checked not to be links.
    state_base: Option<PathBuf>,
    /// A worker could not be recorded, and that was said.
    unrecorded: bool,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("program", &self.spec.program)
            .field("pid", &self.pid())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl Worker {
    /// Start a worker. A recorded worker that outlived the process that started it is
    /// reported in [`leftovers`](Self::leftovers) and on stderr.
    pub fn spawn(mut spec: WorkerSpec) -> Result<Worker, WorkerFailure> {
        // Relative paths are this process's, now, whatever it does with its working
        // directory later: the worker's working directory is pinned (to this one when
        // none is set), and a relative program is found from it.
        let needs_here = !spec.cwd.as_deref().is_some_and(Path::is_absolute);
        let here = match std::env::current_dir() {
            Ok(here) => here,
            Err(error) if needs_here => {
                return Err(WorkerFailure {
                    kind: FailureKind::Spawn(io::Error::new(
                        error.kind(),
                        format!(
                            "this process's working directory, which the worker's relative \
                             paths and default working directory come from: {error}"
                        ),
                    )),
                    request: 0,
                    served: 0,
                    stderr: Tail::default(),
                });
            },
            Err(error) => {
                // Only the record of live workers needs it: go on without one.
                if spec.state_dir.as_deref().is_some_and(Path::is_relative) {
                    eprintln!(
                        "ephyra: warning [worker_state_dir]: workers are not recorded and \
                         leftovers are not reported: this process's working directory, which \
                         the state directory is relative to: {error}"
                    );
                    spec.state_dir = None;
                }
                PathBuf::new()
            },
        };
        let state_base =
            spec.state_dir.as_deref().filter(|d| d.is_relative()).map(|_| here.clone());
        spec.cwd = Some(spec.cwd.map_or_else(|| here.clone(), |dir| here.join(dir)));
        spec.state_dir = spec.state_dir.map(|dir| here.join(dir));
        // A Node worker's coverage is V8's: LLVM's counters would read the relay's work
        // as the inputs'.
        #[cfg(feature = "coverage")]
        if spec.node && spec.llvm_binary.is_some() {
            return Err(WorkerFailure {
                kind: FailureKind::Spawn(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a Node worker (WorkerSpec::node) takes no llvm_coverage: its coverage is V8's",
                )),
                request: 0,
                served: 0,
                stderr: Tail::default(),
            });
        }
        // The two sources would both claim the run's coverage, and only one is read.
        #[cfg(feature = "coverage")]
        if spec.java.is_some() && spec.llvm_binary.is_some() {
            return Err(WorkerFailure {
                kind: FailureKind::Spawn(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a Java worker's coverage is JaCoCo's: it cannot also have llvm_coverage",
                )),
                request: 0,
                served: 0,
                stderr: Tail::default(),
            });
        }
        #[cfg(feature = "coverage")]
        let llvm = match spec.llvm_binary.as_mut() {
            Some(binary) => {
                *binary = find_binary(binary, spec.cwd.as_deref().unwrap_or(&here), &spec.env);
                let source = crate::coverage::llvm_child::LlvmChild::new(
                    binary.clone(),
                    spec.startup_timeout,
                )
                .map_err(|error| {
                    WorkerFailure {
                        kind: FailureKind::Spawn(io::Error::new(
                            error.kind(),
                            format!("the directory for the worker's profiles: {error}"),
                        )),
                        request: 0,
                        served: 0,
                        stderr: Tail::default(),
                    }
                })?;
                Some(Arc::new(source))
            },
            None => None,
        };
        if let Some(dir) = &spec.state_dir
            && let Err(why) = leftover::prepare(dir, state_base.as_deref())
        {
            eprintln!(
                "ephyra: warning [worker_state_dir]: workers are not recorded and leftovers \
                 are not reported: {why}"
            );
            spec.state_dir = None;
        }
        let leftovers = spec
            .state_dir
            .as_deref()
            .map(|dir| leftover::scan(dir, state_base.as_deref()))
            .unwrap_or_default();
        for left in &leftovers {
            let who = if left.members.first() == Some(&left.pid) {
                "is still running"
            } else {
                "is gone, but processes it started in its group are not"
            };
            eprintln!(
                "ephyra: warning [worker_leftover]: worker {} (recorded in {}) outlived the \
                 process {} that started it and {who}: live processes {:?}; they are not \
                 signalled",
                left.pid,
                left.record.display(),
                left.parent,
                left.members
            );
        }
        // A Java worker's probe table is built first, once.
        #[cfg(feature = "coverage-model")]
        let java = match spec.java.clone() {
            Some(java) => {
                let cwd = spec.cwd.clone().unwrap_or_else(|| here.clone());
                Some(java::prepare(&mut spec, &java, &cwd)?)
            },
            None => None,
        };
        let mut worker = Worker {
            spec,
            live: None,
            next_id: 1,
            stats: Arc::default(),
            #[cfg(feature = "coverage-model")]
            coverage: Arc::new(crate::coverage::wire::WireCoverage::new()),
            #[cfg(feature = "coverage")]
            llvm,
            #[cfg(feature = "coverage-model")]
            java,
            warnings: Vec::new(),
            leftovers,
            state_base,
            unrecorded: false,
        };
        #[cfg(feature = "coverage-model")]
        if let Some(table) = &worker.java {
            worker.coverage.set_standing_notes(table.notes().to_vec());
        }
        #[cfg(feature = "coverage-model")]
        worker.read_sources_below(&here);
        worker.live = Some(worker.start()?);
        Ok(worker)
    }

    /// The coverage this worker reports in the `ephyra` key of its replies, as a
    /// source for [`Config::coverage_source`](crate::Config::coverage_source). Take it
    /// before the property's closure moves the worker. The format is the generic wire
    /// format of [`coverage::wire`](crate::coverage::wire); `ephyra worker-shim python`
    /// writes out a Python worker that speaks it. A [Node worker](WorkerSpec::node)'s
    /// coverage is V8's, which the driver takes itself after each reply.
    ///
    /// With `WorkerSpec::llvm_coverage` (feature `coverage`), the source reads the worker's own LLVM
    /// counters instead, and the `ephyra` key of its replies is ignored.
    #[cfg(feature = "coverage-model")]
    pub fn coverage_source(&self) -> crate::config::SourceHandle {
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            return crate::config::SourceHandle::new(Arc::clone(llvm) as _);
        }
        crate::config::SourceHandle::new(Arc::clone(&self.coverage) as _)
    }

    /// The LLVM child source, for tests that look inside it.
    #[cfg(all(test, feature = "coverage"))]
    pub(crate) fn llvm_source(&self) -> Option<Arc<crate::coverage::llvm_child::LlvmChild>> {
        self.llvm.clone()
    }

    /// An observer for [`Config::observer`](crate::Config::observer), so the report
    /// says how many worker processes this one started, and how many requests crashed or
    /// timed out, during each run. A process started before the run (by
    /// [`Worker::spawn`], say) is not counted: `0 spawns` means the run kept the
    /// process it found. Take it before the property's closure moves the worker.
    pub fn observer(&self) -> crate::config::Observer {
        let base = Mutex::new(*lock(&self.stats));
        crate::config::Observer::new(Arc::new(StatsObserver {
            stats: Arc::clone(&self.stats),
            base,
        }))
    }

    /// Install the coverage source's reader of file contents: files below
    /// [`WorkerSpec::source_roots`] only.
    #[cfg(feature = "coverage-model")]
    fn read_sources_below(&self, here: &Path) {
        if self.spec.source_roots.is_empty() {
            return;
        }
        // Each root as given and with its links and `..` resolved, whichever way the
        // worker names its files.
        let roots: Vec<PathBuf> = self
            .spec
            .source_roots
            .iter()
            .map(|r| here.join(r))
            .flat_map(|r| [r.canonicalize().ok(), Some(r)])
            .flatten()
            .collect();
        let cwd = self.spec.cwd.clone().unwrap_or_else(|| here.to_path_buf());
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            let (roots, cwd) = (roots.clone(), cwd.clone());
            llvm.set_reader(Box::new(move |file| read_source(&roots, &cwd, file)));
        }
        self.coverage.set_reader(Box::new(move |file| read_source(&roots, &cwd, file)));
    }

    /// Send `input` and return the reply's `output`. A failure tears the worker down; the
    /// next call starts a fresh one.
    ///
    /// # Panics
    ///
    /// If `input` does not serialize to JSON (a map with non-string keys, say): that is a
    /// bug in the property, not something the worker did.
    pub fn call<I: Serialize + ?Sized, O: DeserializeOwned>(
        &mut self,
        input: &I,
    ) -> Result<O, WorkerFailure> {
        let input = serde_json::to_value(input)
            .unwrap_or_else(|e| panic!("worker input does not serialize to JSON: {e}"));
        let (request, served, output) = self.exchange(&input)?;
        serde_json::from_value(output).map_err(|e| {
            self.count(|stats| {
                stats.failures += 1;
                stats.answered -= 1;
            });
            let mut live = self.live.take();
            let stderr = live.as_mut().map_or_else(Tail::default, |live| {
                live.teardown();
                live.tail.tail()
            });
            WorkerFailure {
                kind: FailureKind::Protocol {
                    // serde quotes parts of the output as they are: escape them.
                    detail: format!(
                        "its output does not have the expected type: {}",
                        failure::bounded(&e.to_string())
                    ),
                },
                request,
                served,
                stderr,
            }
        })
    }

    /// [`call`](Self::call) for a property without serde types: `input` is JSON text,
    /// and so is the output returned.
    ///
    /// # Panics
    ///
    /// If `input` is not JSON.
    pub fn call_line(&mut self, input: &str) -> Result<String, WorkerFailure> {
        let input: Value =
            serde_json::from_str(input).unwrap_or_else(|e| panic!("worker input is not JSON: {e}"));
        let (_, _, output) = self.exchange(&input)?;
        Ok(output.to_string())
    }

    /// Stop the worker now (as [`stop`](Self::stop) does); the next call starts a fresh
    /// one.
    pub fn recycle(&mut self) {
        let _ = self.stop();
    }

    /// Close the worker's stdin, wait up to the [grace](WorkerSpec::grace) period for it
    /// to exit, kill its process group, and reap it. `None` if no worker was running.
    /// Dropping a `Worker` does the same.
    pub fn stop(&mut self) -> Option<Stopped> {
        let mut live = self.live.take()?;
        Some(live.stop(self.spec.grace))
    }

    /// The pid (and process-group id) of the running worker, if one is running.
    pub fn pid(&self) -> Option<u32> {
        self.live.as_ref().map(|l| l.pid)
    }

    /// What the worker did so far.
    pub fn stats(&self) -> WorkerStats {
        *lock(&self.stats)
    }

    fn count(&self, f: impl FnOnce(&mut WorkerStats)) {
        f(&mut lock(&self.stats));
    }

    /// What workers did that was not blamed on an input: died, wrote to stdout or closed
    /// it between requests; crashed or broke the protocol with a request in flight that a
    /// fresh worker then answered, or failed differently on; or did not exit cleanly
    /// when replaced by the restart policy.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Workers of earlier runs that outlived the process that started them, found when
    /// this one was spawned.
    pub fn leftovers(&self) -> &[Leftover] {
        &self.leftovers
    }

    /// One request and its reply: the request id, how many requests the worker had
    /// answered before, and the reply's output.
    fn exchange(&mut self, input: &Value) -> Result<(u64, u64, Value), WorkerFailure> {
        self.check_between_requests();
        self.retire_if_due();
        // A source that reports each line once per worker process starts a run afresh.
        #[cfg(feature = "coverage-model")]
        if self.coverage.take_recycle() {
            self.recycle();
        }
        let result = match self.attempt(input) {
            // A worker that had answered before and then crashed or broke the protocol with
            // this request in flight may have been doing so already, from what followed its
            // last reply (a death, a stray line, a closed stdout): it comes too late to tell.
            // The request goes once more to a fresh worker, and only a failure there is
            // blamed on it. A bad reply that carries this request's id is this request's.
            Err((first, true)) if first.served > 0 => {
                #[cfg(feature = "coverage")]
                if let Some(llvm) = &self.llvm {
                    llvm.retrying();
                }
                let retried = self.attempt(input).map_err(|(failure, _)| failure);
                let at = format!(
                    "with request {} in flight, after answering {} request{}",
                    first.request,
                    first.served,
                    plural(first.served)
                );
                match &retried {
                    Ok((request, _, _)) => {
                        self.warn(format!(
                            "{} {at}; the same input was then answered by a fresh worker \
                             (request {request}), so this is not blamed on it",
                            first.what()
                        ));
                    },
                    Err(again) if again.signature() != first.signature() => {
                        self.warn(format!(
                            "{} {at}; the same input then failed differently on a fresh worker \
                             (request {}), which is what is reported (the first worker wrote {} \
                             bytes to stderr)",
                            first.what(),
                            again.request,
                            first.stderr.total
                        ));
                    },
                    Err(_) => {},
                }
                retried
            },
            result => result.map_err(|(failure, _)| failure),
        };
        if let Err(_failure) = &result {
            self.count(|stats| stats.failures += 1);
            #[cfg(feature = "coverage-model")]
            self.coverage.failed(&format!("request {}: {}", _failure.request, _failure.what()));
        }
        result
    }

    /// One request to the current worker (started first if there is none): the request
    /// id, how many requests the worker had answered before, and the reply's output. A
    /// failure comes with whether it may have been caused by what the worker did before
    /// the request was written.
    fn attempt(&mut self, input: &Value) -> Result<(u64, u64, Value), (WorkerFailure, bool)> {
        let id = self.next_id;
        self.next_id += 1;
        let mut live = match self.live.take() {
            Some(live) => live,
            None => self.start().map_err(|f| (WorkerFailure { request: id, ..f }, false))?,
        };
        let limit = if live.served == 0 {
            self.spec.timeout.saturating_add(self.spec.startup_timeout)
        } else {
            self.spec.timeout
        };
        let mut line = Vec::new();
        write_request(&mut line, id, input, limit);
        let served = live.served;
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            llvm.sending();
        }
        let failed = |live: &mut Live, kind: FailureKind| {
            live.teardown();
            WorkerFailure { kind, request: id, served, stderr: live.tail.tail() }
        };
        // What made the worker unusable after it replied: it is replaced, not blamed.
        let mut broken = None;
        let prepared = node::prepare(&mut live, &self.spec, limit);
        // A failure before the request was written (a Node worker's coverage, taken first)
        // is not the request's own: a worker that had answered before is retried fresh.
        let unsent = prepared.is_err();
        let transacted = prepared
            .and_then(|()| live.transact(&line, limit, self.spec.max_message))
            // What a Node worker writes may hold lone surrogates, which serde rejects.
            .map(|reply| if self.spec.node { node::well_formed(reply) } else { reply });
        let output = match transacted {
            Ok(reply) => {
                match parse_reply(&reply, id) {
                    Ok((output, ephyra)) => {
                        #[cfg(feature = "coverage")]
                        if let Some(llvm) = &self.llvm {
                            llvm.replied();
                        }
                        match node::coverage(&mut live, ephyra, self.spec.timeout) {
                            Ok(node::Covered::Wire(_ephyra)) => {
                                #[cfg(feature = "coverage-model")]
                                self.take_coverage(id, _ephyra.as_ref());
                            },
                            Ok(node::Covered::Missing(_why)) => {
                                #[cfg(feature = "coverage-model")]
                                {
                                    self.coverage.reply(None);
                                    self.coverage.failed(&format!("request {id}: {_why}"));
                                }
                            },
                            Err(what) => {
                                #[cfg(feature = "coverage-model")]
                                {
                                    self.coverage.reply(None);
                                    self.coverage.failed(&format!("request {id}: worker {what}"));
                                }
                                broken = Some(what);
                            },
                        }
                        output
                    },
                    Err((detail, ours)) => {
                        return Err((failed(&mut live, FailureKind::Protocol { detail }), !ours));
                    },
                }
            },
            Err(kind) => {
                self.count(|stats| {
                    match kind {
                        FailureKind::Crashed { .. } => stats.crashes += 1,
                        FailureKind::TimedOut { .. } => stats.timeouts += 1,
                        _ => {},
                    }
                });
                let early = unsent
                    || matches!(kind, FailureKind::Crashed { .. } | FailureKind::Protocol { .. });
                return Err((failed(&mut live, kind), early));
            },
        };
        live.served += 1;
        self.count(|stats| stats.answered += 1);
        match broken {
            Some(what) => {
                live.teardown();
                self.warn(format!(
                    "worker {what} after answering request {id}, before its coverage was taken; \
                     that request's coverage is missing, and a fresh worker takes the next one"
                ));
            },
            None => self.live = Some(live),
        }
        Ok((id, served, output))
    }

    /// Feed a reply's `ephyra` key to the coverage source: as it is, or, for a Java
    /// worker, its probes as lines.
    #[cfg(feature = "coverage-model")]
    fn take_coverage(&self, id: u64, ephyra: Option<&Value>) {
        let Some(table) = &self.java else {
            self.coverage.reply(ephyra);
            return;
        };
        let translated = table.translate(ephyra);
        for (class, name) in &translated.unknown {
            self.coverage.note_once(*class, || crate::coverage::jacoco::unknown_note(*class, name));
        }
        self.coverage.reply(Some(&translated.ephyra));
        if let Some(why) = translated.missing {
            self.coverage.failed(&format!("request {id}: {why}"));
        }
    }

    /// Note something a worker did that is not blamed on an input.
    fn warn(&mut self, note: String) {
        self.count(|stats| stats.between_requests += 1);
        eprintln!("ephyra: warning [worker_between_requests]: {note}");
        self.warnings.push(note);
    }

    /// Stop a worker the restart policy says is due for replacement. A worker that does
    /// not then exit with code 0 by itself is noted.
    fn retire_if_due(&mut self) {
        let Some(live) = &self.live else {
            return;
        };
        let served = live.served;
        let due = match self.spec.restart {
            Restart::AfterWorkerFailure => false,
            Restart::EveryN(n) => served >= n.max(1),
            Restart::EveryCase => served > 0,
        };
        if !due {
            return;
        }
        match self.stop() {
            Some(Stopped { exit: Exit::Code(0), killed: false }) | None => {},
            Some(Stopped { killed: true, .. }) => {
                self.warn(format!(
                    "worker did not exit within {} of its stdin closing, when it was replaced \
                     after answering {served} request{}, and was killed",
                    failure::millis(self.spec.grace),
                    plural(served)
                ));
            },
            Some(Stopped { exit, .. }) => {
                self.warn(format!(
                    "worker {exit} when it was replaced after answering {served} request{}",
                    plural(served)
                ));
            },
        }
    }

    /// A worker that died or wrote to stdout since its last reply is replaced before the
    /// request is sent, and noted, not blamed.
    fn check_between_requests(&mut self) {
        let Some(live) = &mut self.live else {
            return;
        };
        let Some(what) = live.between_requests() else {
            return;
        };
        let note = format!(
            "worker {what} after answering {} request{}; a fresh worker took the next one",
            live.served,
            plural(live.served)
        );
        live.teardown();
        self.live = None;
        self.warn(note);
    }

    fn start(&mut self) -> Result<Live, WorkerFailure> {
        let spawn_failure = |error| {
            WorkerFailure {
                kind: FailureKind::Spawn(error),
                request: 0,
                served: 0,
                stderr: Tail::default(),
            }
        };
        if sys::sigpipe_is_default() {
            return Err(spawn_failure(io::Error::other(
                "SIGPIPE has its default action in this process, so a worker that dies \
                 while a request is written would kill it; ignore SIGPIPE (Rust's default)",
            )));
        }
        if sys::children_reaped_automatically() {
            return Err(spawn_failure(io::Error::other(
                "SIGCHLD is ignored (or SA_NOCLDWAIT is set) in this process, so the kernel \
                 reaps a worker as it exits, and its exit status and process group are lost",
            )));
        }
        let spec = &self.spec;
        let program = match &spec.cwd {
            Some(cwd) if spec.program.is_relative() && spec.program.components().count() > 1 => {
                cwd.join(&spec.program)
            },
            _ => spec.program.clone(),
        };
        let env = spec.env.resolve(std::env::vars_os());
        #[cfg(feature = "coverage-model")]
        let env = if spec.jvm { java::jvm_env(env, &spec.env) } else { env };
        let mut command = Command::new(&program);
        command
            .args(&spec.args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        sys::die_with_parent(&mut command);
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            llvm.starting();
            command.env("LLVM_PROFILE_FILE", llvm.profile_pattern());
        }
        let mut child = command.spawn().map_err(|e| {
            spawn_failure(io::Error::new(e.kind(), format!("{}: {e}", program.display())))
        })?;
        self.count(|stats| stats.spawns += 1);
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            llvm.started(child.id());
        }
        #[cfg(feature = "coverage-model")]
        self.coverage.process_started();
        #[cfg(feature = "coverage-model")]
        if let Some(table) = &self.java {
            self.coverage.announce(table.announce());
        }
        let pid = child.id();
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("all three are piped");
        };
        let mut live = Live {
            pid,
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr: Some(stderr),
            out: Vec::new(),
            tail: Ring::new(spec.stderr_tail),
            served: 0,
            record: None,
            node: node::Session::default(),
        };
        let pipes = [
            live.stdin.as_ref().map(AsRawFd::as_raw_fd),
            live.stdout.as_ref().map(AsRawFd::as_raw_fd),
            live.stderr.as_ref().map(AsRawFd::as_raw_fd),
        ];
        for fd in pipes.into_iter().flatten() {
            if let Err(error) = sys::set_nonblocking(&fd) {
                live.teardown();
                return Err(spawn_failure(error));
            }
        }
        if let Some(dir) = spec.state_dir.as_deref() {
            match leftover::record(dir, self.state_base.as_deref(), pid) {
                Ok(record) => live.record = Some(record),
                Err(why) if !self.unrecorded => {
                    self.unrecorded = true;
                    eprintln!(
                        "ephyra: warning [worker_state_dir]: worker {pid} is not recorded, so \
                         the next run cannot report it if it outlives this one: {why}"
                    );
                },
                Err(_) => {},
            }
        }
        Ok(live)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
        #[cfg(feature = "coverage")]
        if let Some(llvm) = &self.llvm {
            llvm.stopped();
        }
    }
}

/// The binary `WorkerSpec::llvm_coverage` names, found as the program is: a
/// relative path with a directory part from the worker's working directory
/// `cwd`, a bare name on the `PATH` the worker runs with (`/bin:/usr/bin`,
/// what execvp searches, when its environment sets none), else in `cwd`.
#[cfg(feature = "coverage")]
fn find_binary(binary: &Path, cwd: &Path, env: &Env) -> PathBuf {
    if binary.is_absolute() {
        return binary.to_path_buf();
    }
    if binary.components().count() == 1 {
        let path = env
            .resolve(std::env::vars_os())
            .into_iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
            // What execvp searches without one (glibc's default path).
            .unwrap_or_else(|| "/bin:/usr/bin".into());
        let mut found = std::env::split_paths(&path).map(|dir| cwd.join(dir).join(binary));
        if let Some(found) =
            found.find(|candidate| candidate.is_file() && sys::executable(candidate))
        {
            return found;
        }
    }
    cwd.join(binary)
}

/// The request line: the input in canonical JSON, behind the id, seed and deadline.
fn write_request(out: &mut Vec<u8>, id: u64, input: &Value, limit: Duration) {
    let mut canonical = Vec::new();
    write_canonical(&mut canonical, input);
    let deadline = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let seed = fnv1a(&canonical);
    let head = format!("{{\"id\":{id},\"seed\":{seed},\"deadline_ms\":{deadline},\"input\":");
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&canonical);
    out.extend_from_slice(b"}\n");
}

/// The `seed` a request for `input` carries: FNV-1a 64 over its canonical JSON, object
/// keys sorted at every depth. A `HashMap` gives the same seed whatever its order; a
/// `HashSet` does not, since it serializes as an array.
pub fn seed_of<T: Serialize + ?Sized>(input: &T) -> Result<u64, serde_json::Error> {
    let mut canonical = Vec::new();
    write_canonical(&mut canonical, &serde_json::to_value(input)?);
    Ok(fnv1a(&canonical))
}

fn write_canonical(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Object(map) => write_object(out, map.iter()),
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(out, item);
            }
            out.push(b']');
        },
        scalar => out.extend_from_slice(scalar.to_string().as_bytes()),
    }
}

/// An object with its keys sorted, whatever order `entries` come in (with serde_json's
/// `preserve_order`, the insertion order).
fn write_object<'a>(out: &mut Vec<u8>, entries: impl Iterator<Item = (&'a String, &'a Value)>) {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    out.push(b'{');
    for (i, (key, value)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(Value::String(key.clone()).to_string().as_bytes());
        out.push(b':');
        write_canonical(out, value);
    }
    out.push(b'}');
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let (offset, prime) = (0xcbf2_9ce4_8422_2325, 0x100_0000_01b3);
    bytes.iter().fold(offset, |h, &b| (h ^ u64::from(b)).wrapping_mul(prime))
}

/// The output of the reply `line` to request `id`, with its `ephyra` key if it has one,
/// or what is wrong with it and whether the line is that request's (it has its id), not
/// something written before.
fn parse_reply(line: &[u8], id: u64) -> Result<(Value, Option<Value>), (String, bool)> {
    let bad = |why: &str, ours: bool| (format!("{why}: {}", failure::excerpt(line)), ours);
    let Ok(Value::Object(mut reply)) = serde_json::from_slice::<Value>(line) else {
        return Err(bad("its reply is not a JSON object", false));
    };
    match reply.get("id").and_then(Value::as_u64) {
        Some(got) if got == id => {},
        Some(got) => return Err(bad(&format!("its reply has id {got}, not {id}"), false)),
        None => return Err(bad("its reply has no numeric id", false)),
    }
    let output = reply.remove("output").ok_or_else(|| bad("its reply has no output", true))?;
    Ok((output, reply.remove("ephyra")))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A worker's [`observer`](Worker::observer): its counts since the run started.
struct StatsObserver {
    stats: Arc<Mutex<WorkerStats>>,
    base: Mutex<WorkerStats>,
}

impl crate::config::RunObserver for StatsObserver {
    fn start_run(&self) {
        *lock(&self.base) = *lock(&self.stats);
    }

    fn worker(&self) -> Option<crate::report::WorkerSummary> {
        let (now, base) = (*lock(&self.stats), *lock(&self.base));
        Some(crate::report::WorkerSummary::new(
            now.spawns - base.spawns,
            now.crashes - base.crashes,
            now.timeouts - base.timeouts,
        ))
    }
}

/// The largest file the coverage grid shows the contents of.
#[cfg(feature = "coverage-model")]
const MAX_SOURCE: u64 = 2_000_000;

/// The contents of `file`, a file named by the worker's coverage, when it lies below
/// one of `roots` and the rules of [`WorkerSpec::source_roots`] allow reading it. A
/// relative name is the worker's, from its working directory `cwd`.
#[cfg(feature = "coverage-model")]
fn read_source(roots: &[PathBuf], cwd: &Path, file: &str) -> Option<String> {
    use std::path::Component;
    let path = cwd.join(file);
    roots.iter().find_map(|root| {
        let below = path.strip_prefix(root).ok()?;
        let names: Vec<&OsStr> = below
            .components()
            .map(|c| {
                match c {
                    Component::Normal(name) if !name.as_encoded_bytes().starts_with(b".") => {
                        Some(name)
                    },
                    _ => None,
                }
            })
            .collect::<Option<_>>()?;
        String::from_utf8(sys::read_beneath(root, &names, MAX_SOURCE)?).ok()
    })
}

/// The last bytes of a stream.
struct Ring {
    cap: usize,
    bytes: std::collections::VecDeque<u8>,
    total: u64,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Ring { cap, bytes: std::collections::VecDeque::new(), total: 0 }
    }

    fn push(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        let data = &data[data.len().saturating_sub(self.cap)..];
        let overflow = (self.bytes.len() + data.len()).saturating_sub(self.cap);
        self.bytes.drain(..overflow);
        self.bytes.extend(data);
    }

    fn tail(&self) -> Tail {
        let (a, b) = self.bytes.as_slices();
        let raw = [a, b].concat();
        Tail { text: failure::escape(&raw), kept: raw.len(), total: self.total }
    }
}

/// A running worker. Owned by one thread, which alone signals and reaps it.
struct Live {
    pid: u32,
    /// `None` once reaped (or given up on): from then on the pid is never signalled.
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    /// Stdout bytes read and not yet consumed.
    out: Vec<u8>,
    tail: Ring,
    served: u64,
    /// The worker's record, and its start time.
    record: Option<(PathBuf, u64)>,
    /// A Node worker's state.
    node: node::Session,
}

/// What reading a pipe without blocking found.
enum Drained {
    Open,
    Eof,
}

impl Live {
    /// How the worker exited, if it did, without reaping it. Once reaped it counts as
    /// exited, with an unknown status.
    fn exited(&self) -> Option<Exit> {
        if self.child.is_none() {
            return Some(Exit::Unknown);
        }
        match sys::exited(self.pid) {
            Ok(exit) => exit,
            // ECHILD: something else in this process reaped it.
            Err(_) => Some(Exit::Unknown),
        }
    }

    /// Write `request`, then read one reply line, within `limit`. A reply that arrived
    /// wins over the exit that followed it.
    fn transact(
        &mut self,
        request: &[u8],
        limit: Duration,
        max: usize,
    ) -> Result<Vec<u8>, FailureKind> {
        let mut deadline = later(limit);
        let mut written = 0;
        let mut broken_stdin = false;
        // Once no reply can come, the wait left for the exit to show.
        let mut cut = None;
        loop {
            if let Some(line) = self.next_line(max) {
                return line;
            }
            // The time first, then the exit: a worker that exited by then is a crash, not
            // a timeout, however close to the deadline.
            let now = Instant::now();
            if let Some(exit) = self.exited() {
                // Everything the worker wrote before it exited is in the pipe now.
                let _ = self.drain_stdout(max);
                self.drain_stderr();
                return self.next_line(max).unwrap_or(Err(FailureKind::Crashed { exit }));
            }
            if self.stdout.is_none() {
                cut_short(&mut deadline, &mut cut);
            }
            if now >= deadline {
                let what = match (self.stdout.is_none(), broken_stdin) {
                    (false, false) => return Err(FailureKind::TimedOut { after: limit }),
                    (true, false) => "it closed its stdout without replying",
                    (false, true) => "it closed its stdin before reading the whole request",
                    (true, true) => {
                        "it closed its stdout without replying, and its stdin before reading \
                         the whole request"
                    },
                };
                let waited = failure::millis(cut.unwrap_or(limit));
                return Err(FailureKind::Protocol {
                    detail: format!("{what}, and had not exited {waited} later"),
                });
            }
            let writing = written < request.len() && !broken_stdin;
            // The pipes to watch, each with its place in `fds`.
            let mut fds = Vec::with_capacity(3);
            let mut slot = |fd: Option<std::os::fd::RawFd>, write: bool| {
                fd.map(|fd| {
                    fds.push((fd, write));
                    fds.len() - 1
                })
            };
            let stdin = slot(self.stdin.as_ref().filter(|_| writing).map(AsRawFd::as_raw_fd), true);
            let stdout = slot(self.stdout.as_ref().map(AsRawFd::as_raw_fd), false);
            let stderr = slot(self.stderr.as_ref().map(AsRawFd::as_raw_fd), false);
            let ready = match sys::poll(&fds, (deadline - now).min(TICK)) {
                Ok(ready) => ready,
                Err(error) => {
                    return Err(FailureKind::Protocol {
                        detail: format!("polling its pipes failed: {error}"),
                    });
                },
            };
            if stdin.is_some_and(|i| ready[i].write) {
                match self.write_some(&request[written..]) {
                    Ok(n) => written += n,
                    Err(_) => {
                        // The request cannot arrive whole now: wait only for the exit, if
                        // that is what closed the pipe.
                        broken_stdin = true;
                        cut_short(&mut deadline, &mut cut);
                    },
                }
            }
            if stdout.is_some_and(|i| ready[i].read) {
                let _ = self.drain_stdout(max);
            }
            if stderr.is_some_and(|i| ready[i].read) {
                self.drain_stderr();
            }
        }
    }

    /// Between requests: whether the worker exited or wrote to stdout since its reply.
    fn between_requests(&mut self) -> Option<String> {
        self.drain_stderr();
        if let Some(exit) = self.exited() {
            return Some(exit.to_string());
        }
        let eof = matches!(self.drain_stdout(4096), Drained::Eof);
        if !self.out.is_empty() {
            let unsolicited = failure::excerpt(&self.out);
            return Some(format!("wrote to stdout without a request ({unsolicited})"));
        }
        eof.then(|| "closed its stdout".to_string())
    }

    /// The next complete line on stdout, or the protocol error of a line longer than
    /// `max` bytes, complete or not.
    fn next_line(&mut self, max: usize) -> Option<Result<Vec<u8>, FailureKind>> {
        match self.out.iter().position(|&b| b == b'\n') {
            Some(end) if end <= max => {
                let mut line: Vec<u8> = self.out.drain(..=end).collect();
                line.pop();
                Some(Ok(line))
            },
            Some(_) => Some(Err(oversize(max))),
            None if self.out.len() > max => Some(Err(oversize(max))),
            None => None,
        }
    }

    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(stdin) = &mut self.stdin else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        loop {
            match stdin.write(bytes) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                Err(e) => return Err(e),
            }
        }
    }

    /// Read what stdout has without blocking, keeping at most a little over `max` bytes.
    fn drain_stdout(&mut self, max: usize) -> Drained {
        let Some(stdout) = &mut self.stdout else {
            return Drained::Eof;
        };
        let mut chunk = [0u8; 16 * 1024];
        while self.out.len() <= max {
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    self.stdout = None;
                    return Drained::Eof;
                },
                Ok(n) => self.out.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.stdout = None;
                    return Drained::Eof;
                },
            }
        }
        Drained::Open
    }

    /// Read what stderr has without blocking into the tail.
    fn drain_stderr(&mut self) {
        let Some(stderr) = &mut self.stderr else {
            return;
        };
        let mut chunk = [0u8; 16 * 1024];
        // Bounded, in case a grandchild writes without end.
        for _ in 0..64 {
            match stderr.read(&mut chunk) {
                Ok(0) => {
                    self.stderr = None;
                    return;
                },
                Ok(n) => self.tail.push(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.stderr = None;
                    return;
                },
            }
        }
    }

    /// A graceful stop: close stdin, wait up to `grace` for the worker to exit, then tear
    /// it down.
    fn stop(&mut self, grace: Duration) -> Stopped {
        self.stdin = None;
        let deadline = later(grace);
        let mut exited = self.exited();
        while exited.is_none() && Instant::now() < deadline {
            let mut fds = Vec::new();
            if let Some(stdout) = &self.stdout {
                fds.push((stdout.as_raw_fd(), false));
            }
            if let Some(stderr) = &self.stderr {
                fds.push((stderr.as_raw_fd(), false));
            }
            let _ = sys::poll(&fds, deadline.saturating_duration_since(Instant::now()).min(TICK));
            // What the worker says while it stops is nobody's reply.
            let _ = self.drain_stdout(0);
            self.out.clear();
            self.drain_stderr();
            exited = self.exited();
        }
        let exit = self.teardown();
        Stopped { exit: exited.unwrap_or(exit), killed: exited.is_none() }
    }

    /// Kill the worker's process group, then reap the worker: every way a worker ends
    /// comes through here. The group is signalled only while the worker is unreaped, so
    /// its id (the worker's pid) still names it. Returns how the worker ended.
    fn teardown(&mut self) -> Exit {
        self.stdin = None;
        let Some(mut child) = self.child.take() else {
            return Exit::Unknown;
        };
        // Unreaped (we hold the only Child, and only this function reaps it): the pid is
        // ours, alive or a zombie, so the group id is too. A zombie leader still names a
        // group whose other members (grandchildren) are killed here. If waitid says the
        // child is not ours to wait for, something else in this process reaped it, the
        // pid may be reused already, and it is not signalled.
        if sys::exited(self.pid).is_err() {
            return Exit::Unknown;
        }
        sys::kill_group(self.pid);
        let deadline = later(REAP_BOUND);
        let exit = loop {
            match sys::exited(self.pid) {
                Ok(Some(exit)) => break Some(exit),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                },
                Ok(None) => break None,
                Err(_) => break Some(Exit::Unknown),
            }
        };
        self.drain_stderr();
        let Some(exit) = exit else {
            // Not reapable after SIGKILL (stuck in the kernel): leave it, never signal it
            // again, and keep its record so the next run reports it.
            eprintln!(
                "ephyra: warning [worker_unreaped]: worker {} did not exit within {} of \
                 SIGKILL; it is left as it is",
                self.pid,
                failure::millis(REAP_BOUND)
            );
            return Exit::Unknown;
        };
        // While the zombie still holds the group id: did anything of its group outlive
        // SIGKILL (stuck in the kernel)? Then its record stays for the next run's report.
        let survivors = self.record.as_ref().map_or_else(Vec::new, |(_, start)| {
            leftover::members(self.pid, *start).into_iter().filter(|&p| p != self.pid).collect()
        });
        // The reap: the zombie is collected now, and only now can its pid be reused.
        let _ = child.wait();
        if let Some((record, _)) = self.record.take() {
            if survivors.is_empty() {
                let _ = std::fs::remove_file(record);
            } else {
                eprintln!(
                    "ephyra: warning [worker_unreaped]: processes {survivors:?} of worker {}'s \
                     group did not exit on SIGKILL; they are left as they are, and recorded in {}",
                    self.pid,
                    record.display()
                );
            }
        }
        exit
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Once no reply can come, leave only [`EXIT_WAIT`] (or what is left, if less) for the
/// exit to show, the first time.
fn cut_short(deadline: &mut Instant, cut: &mut Option<Duration>) {
    if cut.is_none() {
        let wait = EXIT_WAIT.min(deadline.saturating_duration_since(Instant::now()));
        *cut = Some(wait);
        *deadline = later(wait);
    }
}

/// `now + d`, or a time far enough away when that does not fit.
fn later(d: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(d).or_else(|| now.checked_add(Duration::from_secs(1 << 32))).unwrap_or(now)
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn oversize(max: usize) -> FailureKind {
    FailureKind::Protocol { detail: format!("it wrote a line longer than {max} bytes") }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// The LLVM binary is found as the program is: a bare name on the worker's
    /// `PATH`, or on execvp's default path without one, as an executable only; a
    /// relative path from the worker's directory.
    #[cfg(feature = "coverage")]
    #[test]
    fn the_llvm_binary_is_found_as_the_program_is() {
        let tmp = tempfile::tempdir().unwrap();
        let sh = find_binary(Path::new("sh"), tmp.path(), &Env::clear().remove(["PATH"]));
        assert!(sh == Path::new("/bin/sh") || sh == Path::new("/usr/bin/sh"), "{sh:?}");
        std::fs::write(tmp.path().join("tool"), "").unwrap();
        let env = Env::clear().set("PATH", tmp.path().as_os_str());
        assert_eq!(find_binary(Path::new("tool"), Path::new("/"), &env), Path::new("/tool"));
        assert_eq!(
            find_binary(Path::new("./bin/child"), tmp.path(), &env),
            tmp.path().join("./bin/child")
        );
    }

    #[cfg(feature = "coverage-model")]
    #[test]
    fn sources_are_read_below_the_roots_only() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        for dir in [root.join("pkg"), root.join(".git"), outside.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(root.join("pkg/a.py"), "a = 1\n").unwrap();
        std::fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(root.join(".git/config"), "x").unwrap();
        std::fs::write(outside.join("b.py"), "b = 1\n").unwrap();
        std::fs::write(root.join("big.py"), vec![b'#'; MAX_SOURCE as usize + 1]).unwrap();
        std::fs::write(root.join("bytes.py"), [0xff, 0xfe]).unwrap();
        symlink(outside.join("b.py"), root.join("link.py")).unwrap();
        symlink(&outside, root.join("linkdir")).unwrap();
        let fifo = std::process::Command::new("mkfifo").arg(root.join("fifo.py")).status();
        assert!(fifo.unwrap().success());
        let roots = [root.clone()];
        let read = |cwd: &Path, file: &str| read_source(&roots, cwd, file);
        assert_eq!(read(&root, "pkg/a.py").as_deref(), Some("a = 1\n"));
        assert_eq!(read(&root.join("pkg"), "a.py").as_deref(), Some("a = 1\n"), "relative to cwd");
        // `.` names the directory it is in; paths drop it.
        assert_eq!(read(&root, "./pkg/./a.py").as_deref(), Some("a = 1\n"));
        let absolute = root.join("pkg/a.py");
        assert_eq!(read(&outside, absolute.to_str().unwrap()).as_deref(), Some("a = 1\n"));
        let refused = [
            (".env", "a dot file"),
            (".git/config", "below a dot directory"),
            ("pkg/../pkg/a.py", "a parent component"),
            ("../outside/b.py", "outside the root"),
            ("link.py", "a symlinked file"),
            ("linkdir/b.py", "below a symlinked directory"),
            ("fifo.py", "a FIFO (opening it would block)"),
            ("big.py", "larger than the cap"),
            ("bytes.py", "not UTF-8"),
            ("pkg", "a directory"),
            ("missing.py", "missing"),
            ("", "empty"),
        ];
        for (file, why) in refused {
            assert_eq!(read(&root, file), None, "{file}: {why}");
        }
        assert_eq!(read(&outside, "b.py"), None, "a cwd outside the roots");
    }

    #[test]
    fn env_resolution_is_explicit() {
        let parent = || {
            vec![
                (OsString::from("PATH"), OsString::from("/bin")),
                (OsString::from("SECRET"), OsString::from("x")),
                (OsString::from("LANG"), OsString::from("C")),
            ]
        };
        let keys = |env: Env| -> Vec<OsString> {
            let mut keys: Vec<_> = env.resolve(parent()).into_iter().map(|(k, _)| k).collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(Env::clear()), ["PATH"]);
        let passed = Env::clear().pass(["LANG", "MISSING"]).set("A", "1");
        assert_eq!(keys(passed), ["A", "LANG", "PATH"]);
        assert_eq!(keys(Env::inherit().remove(["SECRET"])), ["LANG", "PATH"]);
        let set = Env::clear().set("PATH", "/mine").resolve(parent());
        assert_eq!(set, [(OsString::from("PATH"), OsString::from("/mine"))]);
    }

    #[test]
    fn requests_are_canonical() {
        let mut a = BTreeMap::new();
        a.insert("b", 1);
        a.insert("a", 2);
        let mut line = Vec::new();
        write_request(&mut line, 7, &serde_json::to_value(&a).unwrap(), Duration::from_secs(2));
        let text = String::from_utf8(line).unwrap();
        let seed = seed_of(&a).unwrap();
        let expected = format!(
            "{{\"id\":7,\"seed\":{seed},\"deadline_ms\":2000,\"input\":{{\"a\":2,\"b\":1}}}}\n"
        );
        assert_eq!(text, expected);
        let value: Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
        assert_eq!(seed_of(&value).unwrap(), seed);
        // Entries out of order, as `preserve_order` keeps them, are written sorted.
        let (b, a, one, two) = ("b".to_string(), "a".to_string(), Value::from(1), Value::from(2));
        let mut object = Vec::new();
        write_object(&mut object, [(&b, &one), (&a, &two)].into_iter());
        assert_eq!(object, br#"{"a":2,"b":1}"#);
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn replies_must_echo_the_id_and_carry_an_output() {
        assert_eq!(parse_reply(br#"{"id":3,"output":[1]}"#, 3), Ok((serde_json::json!([1]), None)));
        assert_eq!(
            parse_reply(br#"{"id":3,"output":1,"ephyra":{"cov":{}}}"#, 3),
            Ok((serde_json::json!(1), Some(serde_json::json!({"cov": {}}))))
        );
        let wrong = |line: &[u8], want: &str, ours: bool| {
            let (detail, got_ours) = parse_reply(line, 3).unwrap_err();
            assert!(detail.contains(want), "{detail}");
            assert_eq!(got_ours, ours, "{detail}");
        };
        wrong(br#"{"id":4,"output":1}"#, "id 4, not 3", false);
        wrong(br#"{"id":3}"#, "no output", true);
        wrong(b"[3]", "not a JSON object", false);
        wrong(br#"{"id":"3","output":1}"#, "no numeric id", false);
    }

    #[test]
    fn the_ring_keeps_the_last_bytes() {
        let mut ring = Ring::new(4);
        ring.push(b"ab");
        ring.push(b"cdef");
        ring.push(b"g");
        assert_eq!(ring.tail(), Tail { text: "defg".into(), kept: 4, total: 7 });
        let mut none = Ring::new(0);
        none.push(b"abc");
        assert_eq!(none.tail(), Tail { text: String::new(), kept: 0, total: 3 });
    }
}
