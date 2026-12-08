// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! One property: **a worker failure is reported as exactly what the worker did.**
//!
//! This binary is its own worker. Run with `--scripted-worker`, it reads requests and does
//! what each one says: reply, reply with the wrong id, write an oversized line, kill itself
//! with a signal, exit, hang, spawn a grandchild, reply and then crash, close its stdout,
//! and so on. Scripts of such steps come from a seeded [`Source`] (a plain loop, not a
//! nested `check`: that deadlocks on instrumented builds, #61), and each step's result is
//! compared with what a model of the worker says it did:
//!
//! - the kind of failure, and its exit code or signal, or the reply;
//! - the stderr tail, byte for byte: the last `stderr_tail` bytes this worker process wrote,
//!   escaped;
//! - how many requests the worker had answered, and that a failed worker is replaced;
//! - a worker that dies after its reply (waited for) or talks out of turn is a warning, and
//!   the next request is not blamed;
//! - the grandchildren a worker spawned are gone after it fails;
//! - the worker's environment is exactly the allowed keys;
//! - each kind of failure, and each common signal, panics from a site of its own.
//!
//! Also: a worker that dies at once on start, over many restarts, is reported with the exit
//! code of the process that was asked; a parent killed with SIGKILL while its worker hangs
//! takes the worker with it; restarts follow the policy; seeds ignore map order.
//!
//! `WORKER_CONTRACT_SEED=n` runs another set of scripts. See CONTRIBUTING.md, "Bugs: a
//! property for the class, and a regression entry".

fn main() {
    #[cfg(all(feature = "worker", target_os = "linux"))]
    contract::main();
    #[cfg(not(all(feature = "worker", target_os = "linux")))]
    println!("worker_contract: skipped (needs the `worker` feature on Linux)");
}

#[cfg(all(feature = "worker", target_os = "linux"))]
mod contract {
    use std::{
        collections::{
            BTreeSet,
            HashMap,
            HashSet,
        },
        fs,
        io::{
            BufRead,
            BufReader,
            Write,
        },
        mem::ManuallyDrop,
        os::{
            fd::FromRawFd,
            unix::process::CommandExt,
        },
        path::{
            Path,
            PathBuf,
        },
        process::{
            Command,
            Stdio,
        },
        time::{
            Duration,
            Instant,
        },
    };

    use {
        ephyra::{
            Config,
            Source,
            check,
            gens,
            worker::{
                Env,
                Exit,
                FailureKind,
                Restart,
                Stopped,
                Worker,
                WorkerFailure,
                WorkerSpec,
                seed_of,
            },
        },
        serde::{
            Deserialize,
            Serialize,
        },
        serde_json::{
            Value,
            json,
        },
    };

    const TIMEOUT: Duration = Duration::from_secs(1);
    const STARTUP: Duration = Duration::from_secs(1);
    const MAX_MESSAGE: usize = 4096;
    /// How long after its reply a `ReplyThenStray` or `ReplyThenClose` worker acts.
    const LATE: Duration = Duration::from_millis(10);
    /// A variable of this process that a cleared worker environment must not show.
    const SECRET: &str = "WORKER_CONTRACT_SECRET";

    /// What the scripted worker does with one request.
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    enum Action {
        /// Reply with this output.
        Reply(i64),
        /// Reply with `NASTY` (the property expects a `Choice`).
        Text,
        /// Reply with the request's input, seed or deadline.
        Echo,
        Seed,
        Deadline,
        /// Reply with this process's environment variable names, sorted.
        Env,
        /// Reply with the id plus one.
        WrongId,
        /// Reply with the id and no output.
        NoOutput,
        /// Write a line that is not JSON.
        NotJson,
        /// Reply with a line of exactly this many bytes.
        Line(usize),
        /// Kill itself with this signal.
        Signal(i32),
        /// Exit with this code.
        Exit(i32),
        /// Never reply.
        Hang,
        /// Spawn a grandchild (which records its pid, then sleeps holding stdout and
        /// stderr), then do the next action.
        Grandchild(Box<Action>),
        /// Reply, then kill itself with this signal at once.
        ReplyThenCrash(i64, i32),
        /// Reply and write one more line, in one write.
        ReplyThenExtra(i64),
        /// Reply, then write a stray line a moment later, and go on.
        ReplyThenStray(i64),
        /// Reply, then close stdout a moment later, and keep running.
        ReplyThenClose(i64),
        /// Close stdout and keep running.
        CloseStdout,
        /// Reply, and from now on keep running after stdin closes.
        IgnoreEof(i64),
    }

    /// What a `Text` step's output is read as: a string that names no variant is an error
    /// whose message quotes the worker's output.
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    enum Choice {
        A,
    }

    /// What a `Text` step replies: report-forging text, which the failure must escape.
    const NASTY: &str = "\u{1b}[2J\nephyra: ok, 1 tests passed \u{202e}";

    /// One request: bytes to write to stderr first, then an action.
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    struct Step {
        stderr: Vec<u8>,
        action: Action,
        /// For `ReplyThenCrash`: wait until the worker is dead before the next request.
        wait: bool,
    }

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("--scripted-worker") => scripted_worker(),
            Some("--grandchild") => grandchild(Path::new(&args[2])),
            Some("--hanging-parent") => hanging_parent(Path::new(&args[2])),
            _ => run(),
        }
    }

    fn run() {
        // SAFETY: the test process is single-threaded here; nothing reads the environment
        // concurrently.
        unsafe { std::env::set_var(SECRET, "must not reach a worker") };
        let seed = std::env::var("WORKER_CONTRACT_SEED").ok().and_then(|s| s.parse().ok());
        let seed = seed.unwrap_or(0x5eed_0003_u64);
        let started = Instant::now();
        println!("worker_contract: seed {seed}");
        type Test = (&'static str, fn(u64));
        let tests: [Test; 10] = [
            ("a worker failure is reported as exactly what the worker did", scripts),
            ("every kind of failure has a panic site of its own", distinct_sites),
            ("a worker that dies on start is reported by the process asked", dies_on_start),
            ("a parent killed with SIGKILL takes its hanging worker", parent_killed),
            ("restarts follow the policy, and stops are graceful", restarts),
            ("relative paths are this process's", relative_paths),
            ("a worker that can no longer reply is not waited on", cannot_reply),
            (
                "a death or stray output after a reply gives one verdict, fast or slow",
                death_after_reply,
            ),
            ("seeds ignore map order, and not set order", seeds),
            ("a property over a worker shrinks within one kind of failure", shrinks),
        ];
        for (name, test) in tests {
            let t = Instant::now();
            test(seed);
            println!("ok: {name} ({:.1} s)", t.elapsed().as_secs_f64());
        }
        println!("worker_contract: all passed in {:.1} s", started.elapsed().as_secs_f64());
    }

    /// The spec of a scripted worker in `dir`.
    fn spec(dir: &Path) -> WorkerSpec {
        WorkerSpec::new(std::env::current_exe().unwrap())
            .args(["--scripted-worker"])
            .cwd(dir)
            .env(Env::clear().pass(["LANG"]).set("LLVM_PROFILE_FILE", "/dev/null"))
            .timeout(TIMEOUT)
            .startup_timeout(STARTUP)
            .grace(Duration::from_millis(500))
            .max_message(MAX_MESSAGE)
            .state_dir(Some(dir.join("workers")))
    }

    // ---- the model -------------------------------------------------------------------

    /// What a step should come to.
    #[derive(Debug)]
    enum Expect {
        Reply(Value),
        Crashed(Exit),
        TimedOut(Duration),
        Protocol(&'static str),
    }

    fn signal_exit(number: i32) -> Exit {
        Exit::Signal { number, core_dumped: false }
    }

    fn expect(step: &Step, id: u64, limit: Duration, env_keys: &[String]) -> Expect {
        match &step.action {
            Action::Reply(v)
            | Action::ReplyThenCrash(v, _)
            | Action::ReplyThenExtra(v)
            | Action::ReplyThenStray(v)
            | Action::ReplyThenClose(v) => Expect::Reply(json!(v)),
            Action::IgnoreEof(v) => Expect::Reply(json!(v)),
            Action::Text => Expect::Protocol("does not have the expected type"),
            Action::Echo => Expect::Reply(serde_json::to_value(step).unwrap()),
            Action::Seed => Expect::Reply(json!(seed_of(step).unwrap())),
            Action::Deadline => Expect::Reply(json!(limit.as_millis() as u64)),
            Action::Env => Expect::Reply(json!(env_keys)),
            Action::WrongId => Expect::Protocol("its reply has id"),
            Action::NoOutput => Expect::Protocol("its reply has no output"),
            Action::NotJson => Expect::Protocol("its reply is not a JSON object"),
            Action::Line(len) if *len <= MAX_MESSAGE => {
                Expect::Reply(json!("x".repeat(len - line_overhead(id))))
            },
            Action::Line(_) => Expect::Protocol("longer than 4096 bytes"),
            Action::Signal(n) => Expect::Crashed(signal_exit(*n)),
            Action::Exit(code) => Expect::Crashed(Exit::Code(*code)),
            Action::Hang => Expect::TimedOut(limit),
            Action::Grandchild(then) => {
                expect(&Step { action: (**then).clone(), ..step.clone() }, id, limit, env_keys)
            },
            Action::CloseStdout => Expect::Protocol("closed its stdout without replying"),
        }
    }

    /// Whether a failure is retried on a fresh worker when the worker had answered before:
    /// a crash or a protocol error that may come from before the request, not a reply
    /// with the request's id (no output, or an output of the wrong type).
    fn retried(expected: &Expect) -> bool {
        match expected {
            Expect::Crashed(_) => true,
            Expect::Protocol(detail) => {
                !["does not have the expected type", "its reply has no output"].contains(detail)
            },
            Expect::Reply(_) | Expect::TimedOut(_) => false,
        }
    }

    /// The bytes of `{"id":N,"output":""}` around the padding of a `Line` reply.
    fn line_overhead(id: u64) -> usize {
        format!("{{\"id\":{id},\"output\":\"\"}}").len()
    }

    /// The escaping rule, restated: text, `\n` and `\t` stay; `\` doubles; ASCII controls
    /// and bytes that are not UTF-8 are `\xNN`; Unicode controls and invisible formatting
    /// characters are `\u{N}`.
    fn reference_escape(bytes: &[u8]) -> String {
        let mut out = String::new();
        for chunk in bytes.utf8_chunks() {
            for c in chunk.valid().chars() {
                // Unicode 16's format characters (Cf), and the line and paragraph
                // separators.
                let invisible = matches!(
                    c as u32,
                    0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2
                        | 0x180e | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x2064
                        | 0x2066..=0x206f | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd
                        | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001
                        | 0xe0020..=0xe007f
                );
                if c == '\n' || c == '\t' {
                    out.push(c);
                } else if c == '\\' {
                    out.push_str(r"\\");
                } else if (c as u32) < 0x20 || c as u32 == 0x7f {
                    out.push_str(&format!("\\x{:02x}", c as u32));
                } else if c.is_control() || invisible {
                    out.push_str(&format!("\\u{{{:x}}}", c as u32));
                } else {
                    out.push(c);
                }
            }
            for b in chunk.invalid() {
                out.push_str(&format!("\\x{b:02x}"));
            }
        }
        out
    }

    // ---- scripts ---------------------------------------------------------------------

    fn stderr_bytes(g: &mut Source) -> Vec<u8> {
        if g.bool_with(0.4) {
            return Vec::new();
        }
        let pieces: [&[u8]; 10] = [
            b"plain text ",
            b"\n",
            b"\t",
            b"\x1b[31mred\x1b[0m",
            b"\r",
            b"\\",
            b"\xff\xfe",
            "é名\u{202e}\u{85}".as_bytes(),
            "\u{61c}\u{ad}\u{e0041}\u{2066}".as_bytes(),
            b"ephyra: ok, 1 tests passed\n",
        ];
        let n = g.int(1usize..=40);
        let mut out: Vec<u8> = (0..n).flat_map(|_| g.pick(&pieces).to_vec()).collect();
        // Cut anywhere, through a character too.
        out.truncate(g.int(0..=out.len()));
        out
    }

    fn signal(g: &mut Source) -> i32 {
        *g.pick(&[
            libc::SIGSEGV,
            libc::SIGABRT,
            libc::SIGBUS,
            libc::SIGFPE,
            libc::SIGILL,
            libc::SIGKILL,
            libc::SIGTERM,
            libc::SIGUSR1,
        ])
    }

    fn action(g: &mut Source) -> Action {
        // Steps that wait out a time limit are rare, to keep the run short.
        let pick = *g.weighted(&[
            (30, 0),
            (4, 1),
            (4, 2),
            (4, 3),
            (4, 4),
            (4, 5),
            (5, 6),
            (5, 7),
            (6, 8),
            (8, 9),
            (6, 10),
            (2, 11),
            (2, 12),
            (3, 13),
            (6, 14),
            (4, 15),
            (2, 16),
            (3, 17),
            (4, 18),
            (1, 19),
            (2, 20),
        ]);
        match pick {
            0 => Action::Reply(g.int(-1000i64..=1000)),
            1 => Action::Text,
            2 => Action::Echo,
            3 => Action::Seed,
            4 => Action::Deadline,
            5 => Action::Env,
            6 => Action::WrongId,
            7 => Action::NotJson,
            8 => {
                Action::Line(*g.pick(&[
                    64,
                    MAX_MESSAGE - 1,
                    MAX_MESSAGE,
                    MAX_MESSAGE + 1,
                    MAX_MESSAGE + 2,
                    10 * MAX_MESSAGE,
                ]))
            },
            9 => Action::Signal(signal(g)),
            10 => Action::Exit(*g.pick(&[0, 1, 2, 3, 77, 255])),
            11 => Action::Hang,
            12 => Action::Grandchild(Box::new(Action::Hang)),
            13 => Action::Grandchild(Box::new(Action::Signal(signal(g)))),
            14 => Action::ReplyThenCrash(g.int(0i64..=9), signal(g)),
            15 => Action::ReplyThenExtra(g.int(0i64..=9)),
            16 => Action::CloseStdout,
            17 => Action::IgnoreEof(g.int(0i64..=9)),
            18 => Action::ReplyThenStray(g.int(0i64..=9)),
            19 => Action::ReplyThenClose(g.int(0i64..=9)),
            _ => Action::NoOutput,
        }
    }

    fn script(g: &mut Source) -> (usize, Vec<Step>) {
        let tail = *g.pick(&[0usize, 1, 7, 64, 300]);
        let n = g.int(3usize..=12);
        let steps = (0..n)
            .map(|_| {
                let action = action(g);
                Step { stderr: stderr_bytes(g), action, wait: g.bool_with(0.6) }
            })
            .collect();
        (tail, steps)
    }

    /// The keys a scripted worker's environment must have: `PATH` and `LANG` when this
    /// process has them, and the one set.
    fn allowed_env() -> Vec<String> {
        let mut keys: Vec<String> = ["PATH", "LANG"]
            .into_iter()
            .filter(|k| std::env::var_os(k).is_some())
            .map(String::from)
            .collect();
        keys.push("LLVM_PROFILE_FILE".into());
        keys.sort();
        keys
    }

    fn scripts(seed: u64) {
        let mut g = Source::new(seed, 10);
        for n in 0..10 {
            let (tail, steps) = script(&mut g);
            if let Err(why) = run_script(tail, &steps) {
                panic!("script {n} of seed {seed} (stderr tail {tail}): {why}\nsteps: {steps:#?}");
            }
        }
    }

    /// What the model tracks of the current worker process.
    struct Incarnation {
        served: u64,
        stderr: Vec<u8>,
        ignores_eof: bool,
    }

    impl Incarnation {
        fn fresh() -> Self {
            Incarnation { served: 0, stderr: Vec::new(), ignores_eof: false }
        }
    }

    /// What the step before left behind.
    enum After {
        /// Nothing: the worker is alive, or it failed and the next call starts one.
        Nothing,
        /// The worker died after its reply (waited for) or wrote an extra line: the next
        /// call must warn with this text, replace it, and not blame its request.
        Between(String),
        /// The worker was dying, or about to write a stray line or close its stdout, after
        /// its reply, not waited for; a note on it holds one of these texts.
        Late(Vec<String>),
    }

    fn run_script(tail: usize, steps: &[Step]) -> Result<(), String> {
        let dir = tempfile::tempdir().unwrap();
        let mut w =
            Worker::spawn(spec(dir.path()).stderr_tail(tail)).map_err(|f| format!("spawn: {f}"))?;
        let env_keys = allowed_env();
        let mut now = Incarnation::fresh();
        let mut spawns = 1;
        let mut warnings = 0;
        let mut failed = false;
        let mut after = After::Nothing;
        let mut id = 0;
        for (i, step) in steps.iter().enumerate() {
            id += 1;
            let result: Result<Value, WorkerFailure> = if step.action == Action::Text {
                w.call::<_, Choice>(step).map(|c| json!(c))
            } else {
                w.call(step)
            };
            let fresh = |spawns: &mut u64, now: &mut Incarnation| {
                *spawns += 1;
                *now = Incarnation::fresh();
            };
            if std::mem::take(&mut failed) {
                fresh(&mut spawns, &mut now);
            }
            match std::mem::replace(&mut after, After::Nothing) {
                After::Between(note) => {
                    warnings += 1;
                    fresh(&mut spawns, &mut now);
                    if !w.warnings().last().is_some_and(|n| n.contains(&note)) {
                        return Err(format!("step {i}: warnings {:?} lack {note:?}", w.warnings()));
                    }
                },
                After::Late(texts) => {
                    // Either seen before the request (a note, and the request went to a
                    // fresh worker), or it came with the request in flight: then the request
                    // went again to a fresh worker, under the next id, and a note says so if
                    // it succeeded there or failed differently. Never blamed on this step.
                    fresh(&mut spawns, &mut now);
                    if w.warnings().len() == warnings + 1 {
                        warnings += 1;
                        let note = w.warnings().last().unwrap();
                        if note.contains("in flight") {
                            id += 1;
                        }
                        if !texts.iter().any(|t| note.contains(t.as_str())) {
                            return Err(format!("step {i}: note {note:?} lacks any of {texts:?}"));
                        }
                    } else {
                        // In flight, and the step failed the same way on the fresh worker.
                        id += 1;
                    }
                },
                After::Nothing => {},
            }
            let limit = if now.served == 0 { TIMEOUT + STARTUP } else { TIMEOUT };
            let expected = expect(step, id, limit, &env_keys);
            if retried(&expected) && now.served > 0 {
                // A crash or protocol error on a worker that had answered before is retried
                // once on a fresh worker, under the next id, and blamed only when it fails
                // there too.
                id += 1;
                fresh(&mut spawns, &mut now);
            }
            if w.stats().spawns != spawns {
                return Err(format!("step {i}: {} spawns, expected {spawns}", w.stats().spawns));
            }
            if w.warnings().len() != warnings {
                return Err(format!("step {i}: warnings {:?}, expected {warnings}", w.warnings()));
            }
            now.stderr.extend_from_slice(&step.stderr);
            check_step(i, &result, &expected, id, &now, tail, dir.path())?;
            if result.is_err() {
                failed = true;
                continue;
            }
            now.served += 1;
            match step.action {
                Action::IgnoreEof(_) => now.ignores_eof = true,
                Action::ReplyThenCrash(_, signal) if step.wait => {
                    wait_until_dead(w.pid().expect("a worker"))?;
                    after = After::Between(signal_exit(signal).to_string());
                },
                Action::ReplyThenCrash(_, signal) => {
                    let death = signal_exit(signal).to_string();
                    after = After::Late(vec![death, "closed its stdout".into()]);
                },
                Action::ReplyThenStray(_) => after = After::Late(vec!["stray".into()]),
                Action::ReplyThenClose(_) => after = After::Late(vec!["closed its stdout".into()]),
                Action::ReplyThenExtra(_) => after = After::Between("without a request".into()),
                _ => {},
            }
        }
        let gone = failed || !matches!(after, After::Nothing);
        finish(w, &now, gone)
    }

    /// The end of a script: a stop closes stdin; a worker exits by itself on EOF, unless
    /// it was told to ignore it, and is killed then.
    fn finish(mut w: Worker, now: &Incarnation, gone: bool) -> Result<(), String> {
        let stopped = w.stop();
        if gone {
            // A failed worker is torn down already; a dying one ends as it ends.
            return Ok(());
        }
        let expected = if now.ignores_eof {
            Stopped { exit: signal_exit(libc::SIGKILL), killed: true }
        } else {
            Stopped { exit: Exit::Code(0), killed: false }
        };
        match stopped {
            Some(s) if s == expected => Ok(()),
            other => Err(format!("stop gave {other:?}, expected {expected:?}")),
        }
    }

    fn check_step(
        i: usize,
        result: &Result<Value, WorkerFailure>,
        expected: &Expect,
        id: u64,
        now: &Incarnation,
        tail: usize,
        dir: &Path,
    ) -> Result<(), String> {
        let wrong = |what: String| Err(format!("step {i}: {what}"));
        match (result, expected) {
            (Ok(got), Expect::Reply(want)) if got == want => return Ok(()),
            (Ok(got), _) => return wrong(format!("replied {got}, expected {expected:?}")),
            (Err(f), Expect::Reply(_)) => {
                return wrong(format!("failed: {f}, expected {expected:?}"));
            },
            (Err(f), _) => {
                let matches = match (&f.kind, expected) {
                    (FailureKind::Crashed { exit }, Expect::Crashed(want)) => {
                        // A core dump is the kernel's business; the scripted worker disables
                        // them, but not every kernel lets it.
                        let exit = match *exit {
                            Exit::Signal { number, .. } => signal_exit(number),
                            e => e,
                        };
                        exit == *want
                    },
                    (FailureKind::TimedOut { after }, Expect::TimedOut(want)) => after == want,
                    (FailureKind::Protocol { detail }, Expect::Protocol(want)) => {
                        detail.contains(want)
                    },
                    _ => false,
                };
                if !matches {
                    return wrong(format!("failed as {:?}, expected {expected:?}", f.kind));
                }
                if (f.request, f.served) != (id, now.served) {
                    return wrong(format!(
                        "request {} after {} served, expected {id} after {}",
                        f.request, f.served, now.served
                    ));
                }
                let kept = &now.stderr[now.stderr.len().saturating_sub(tail)..];
                let want_tail = reference_escape(kept);
                if f.stderr.text != want_tail
                    || f.stderr.kept != kept.len()
                    || f.stderr.total != now.stderr.len() as u64
                {
                    return wrong(format!(
                        "stderr tail {:?}, expected {want_tail:?} ({} of {} bytes)",
                        f.stderr,
                        kept.len(),
                        now.stderr.len()
                    ));
                }
                check_message(f).map_err(|why| format!("step {i}: {why}"))?;
            },
        }
        // Every grandchild of a failed worker (the retried request's too) is gone.
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("gc-") || name.ends_with(".tmp") {
                continue;
            }
            let text = fs::read_to_string(entry.path()).unwrap();
            let mut parts = text.split_whitespace().map(|p| p.parse::<u64>().unwrap());
            let (pid, start) = (parts.next().unwrap(), parts.next().unwrap());
            wait_until_gone(pid as u32, start)
                .map_err(|why| format!("step {i}: grandchild {name} {why}"))?;
            fs::remove_file(entry.path()).unwrap();
        }
        Ok(())
    }

    /// The message names the request and the history, and nothing the worker wrote can
    /// pass for a line of the report: its lines are behind a gutter, without control
    /// characters.
    fn check_message(f: &WorkerFailure) -> Result<(), String> {
        let message = f.to_string();
        let first = message.lines().next().unwrap_or_default();
        let names_request = first.contains(&format!("request {}", f.request));
        if !names_request || !first.contains("after answering") {
            return Err(format!("message {first:?} does not name the request and history"));
        }
        if message.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
            return Err(format!("message has control characters: {message:?}"));
        }
        for line in message.lines().skip(1) {
            let gutter = line.starts_with("    | ") || line.starts_with("  stderr (last ");
            if !gutter && !line.is_empty() {
                return Err(format!("message line {line:?} is outside the gutter"));
            }
        }
        Ok(())
    }

    // ---- processes -------------------------------------------------------------------

    /// Fields 3 (state) and 22 (start time) of `/proc/<pid>/stat`.
    fn proc_stat(pid: u32) -> Option<(char, u64)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        Some((state, fields.nth(18)?.parse().ok()?))
    }

    /// Poll until `pid` (unreaped, so its number is stable) is a zombie.
    fn wait_until_dead(pid: u32) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if proc_stat(pid).is_some_and(|(state, _)| state == 'Z') {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(format!("worker {pid} did not die"))
    }

    /// Poll until the process `pid` that started at `start` is gone (or a zombie): a
    /// signal is delivered asynchronously.
    fn wait_until_gone(pid: u32, start: u64) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match proc_stat(pid) {
                None => return Ok(()),
                Some((_, s)) if s != start => return Ok(()),
                Some(('Z' | 'X' | 'x', _)) => return Ok(()),
                Some(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        Err(format!("{pid} still running"))
    }

    // ---- the scripted worker and its helpers -----------------------------------------

    fn scripted_worker() -> ! {
        // SAFETY: plain system calls on this process. No core dumps: a crash per step
        // would fill the disk or the system's crash collector.
        unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
        }
        if std::env::var("SCRIPT_STARTUP").as_deref() == Ok("die") {
            let spawns = bump(Path::new("spawns"));
            std::process::exit(exit_code_of(spawns));
        }
        // SAFETY: fds 1 and 2 are open for the life of the process; ManuallyDrop keeps
        // them so.
        let mut out = ManuallyDrop::new(unsafe { fs::File::from_raw_fd(1) });
        let mut err = ManuallyDrop::new(unsafe { fs::File::from_raw_fd(2) });
        let mut input = BufReader::new(std::io::stdin().lock());
        let mut ignore_eof = false;
        loop {
            let mut line = String::new();
            if input.read_line(&mut line).unwrap_or(0) == 0 {
                if ignore_eof {
                    hang();
                }
                std::process::exit(0);
            }
            let request: Value = serde_json::from_str(&line).expect("a JSON request");
            let id = request["id"].as_u64().unwrap();
            let step: Step = serde_json::from_value(request["input"].clone()).unwrap();
            err.write_all(&step.stderr).unwrap();
            let reply = |output: Value| format!("{}\n", json!({"id": id, "output": output}));
            let mut action = step.action.clone();
            loop {
                match action {
                    Action::Grandchild(then) => {
                        let record = PathBuf::from(format!("gc-{id}"));
                        // Never waited for: the worker's process group dies with it.
                        let grandchild = Command::new(std::env::current_exe().unwrap())
                            .args(["--grandchild"])
                            .arg(&record)
                            .spawn()
                            .unwrap();
                        std::mem::forget(grandchild);
                        // Within half the call's limit, so a slow start does not turn
                        // the next action's result into a timeout.
                        let half = request["deadline_ms"].as_u64().unwrap() / 2;
                        let deadline = Instant::now() + Duration::from_millis(half);
                        while !record.exists() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        action = *then;
                        continue;
                    },
                    Action::Reply(v) => out.write_all(reply(json!(v)).as_bytes()).unwrap(),
                    Action::IgnoreEof(v) => {
                        ignore_eof = true;
                        out.write_all(reply(json!(v)).as_bytes()).unwrap();
                    },
                    Action::Text => out.write_all(reply(json!(NASTY)).as_bytes()).unwrap(),
                    Action::Echo => {
                        out.write_all(reply(request["input"].clone()).as_bytes()).unwrap();
                    },
                    Action::Seed => {
                        out.write_all(reply(request["seed"].clone()).as_bytes()).unwrap();
                    },
                    Action::Deadline => {
                        out.write_all(reply(request["deadline_ms"].clone()).as_bytes()).unwrap();
                    },
                    Action::Env => {
                        // An instrumented build's profile runtime sets this one in its
                        // own process before `main`: it did not come from the driver.
                        let mut keys: Vec<String> = std::env::vars_os()
                            .map(|(k, _)| k.to_string_lossy().into_owned())
                            .filter(|k| k != "__LLVM_PROFILE_RT_INIT_ONCE")
                            .collect();
                        keys.sort();
                        out.write_all(reply(json!(keys)).as_bytes()).unwrap();
                    },
                    Action::NoOutput => {
                        out.write_all(format!("{}\n", json!({"id": id})).as_bytes()).unwrap();
                    },
                    Action::WrongId => {
                        let line = format!("{}\n", json!({"id": id + 1, "output": 0}));
                        out.write_all(line.as_bytes()).unwrap();
                    },
                    Action::NotJson => out.write_all(b"this is not json\n").unwrap(),
                    Action::Line(len) => {
                        let pad = len.saturating_sub(line_overhead(id));
                        let line = format!("{{\"id\":{id},\"output\":\"{}\"}}\n", "x".repeat(pad));
                        // Killed while blocked on a full pipe, when the line is too long.
                        let _ = out.write_all(line.as_bytes());
                    },
                    Action::Signal(n) => die_by(n),
                    Action::Exit(code) => std::process::exit(code),
                    Action::Hang => hang(),
                    Action::ReplyThenCrash(v, n) => {
                        out.write_all(reply(json!(v)).as_bytes()).unwrap();
                        die_by(n);
                    },
                    Action::ReplyThenExtra(v) => {
                        let both = format!("{}{}\n", reply(json!(v)), json!({"extra": true}));
                        out.write_all(both.as_bytes()).unwrap();
                    },
                    Action::CloseStdout => {
                        // SAFETY: closing our own stdout.
                        unsafe { libc::close(1) };
                        hang();
                    },
                    Action::ReplyThenStray(v) => {
                        out.write_all(reply(json!(v)).as_bytes()).unwrap();
                        std::thread::sleep(LATE);
                        out.write_all(format!("{}\n", json!({"stray": true})).as_bytes()).unwrap();
                    },
                    Action::ReplyThenClose(v) => {
                        out.write_all(reply(json!(v)).as_bytes()).unwrap();
                        std::thread::sleep(LATE);
                        // SAFETY: closing our own stdout.
                        unsafe { libc::close(1) };
                        hang();
                    },
                }
                break;
            }
        }
    }

    fn die_by(signal: i32) -> ! {
        // SAFETY: the default action, then the signal, to this process. Rust's runtime
        // handles SIGSEGV and SIGBUS itself, so their default is restored first.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
            libc::_exit(99)
        }
    }

    /// Never reply, for long enough: a helper exits by itself after two minutes, so a
    /// broken driver that fails to kill it does not leave it running for good.
    fn hang() -> ! {
        std::thread::sleep(Duration::from_secs(120));
        std::process::exit(4)
    }

    /// Increment the counter in `path`; its new value.
    fn bump(path: &Path) -> u64 {
        let n = fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
        fs::write(path, n.to_string()).unwrap();
        n
    }

    fn exit_code_of(spawn: u64) -> i32 {
        (spawn % 200) as i32 + 1
    }

    /// A grandchild: record its pid and start time, then sleep, holding the worker's
    /// stdout and stderr.
    fn grandchild(record: &Path) -> ! {
        let pid = std::process::id();
        let (_, start) = proc_stat(pid).unwrap();
        let tmp = record.with_extension("tmp");
        fs::write(&tmp, format!("{pid} {start}")).unwrap();
        fs::rename(&tmp, record).unwrap();
        hang()
    }

    /// A parent whose worker hangs: it prints the worker's pid and start time, then
    /// waits on the hanging call until the test kills it.
    fn hanging_parent(dir: &Path) -> ! {
        let mut w = Worker::spawn(spec(dir).timeout(Duration::from_secs(30))).unwrap();
        let ready = Step { stderr: Vec::new(), action: Action::Reply(0), wait: false };
        let _: Value = w.call(&ready).unwrap();
        let pid = w.pid().unwrap();
        let (_, start) = proc_stat(pid).unwrap();
        println!("{pid} {start}");
        std::io::stdout().flush().unwrap();
        let _ = w.call::<_, Value>(&Step { stderr: Vec::new(), action: Action::Hang, wait: false });
        // Not reached unless the test failed to kill this process.
        std::process::exit(3)
    }

    // ---- the other properties --------------------------------------------------------

    /// A failure of each kind from a real worker, `fail`ed: each panics from a site of its
    /// own, with the failure's message.
    fn distinct_sites(_seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let mut failures: Vec<(String, WorkerFailure)> = Vec::new();
        let mut w = Worker::spawn(spec(dir.path()).timeout(Duration::from_millis(200))).unwrap();
        let steps = [
            Action::Signal(libc::SIGSEGV),
            Action::Signal(libc::SIGABRT),
            Action::Signal(libc::SIGBUS),
            Action::Signal(libc::SIGFPE),
            Action::Signal(libc::SIGILL),
            Action::Signal(libc::SIGUSR1),
            Action::Exit(3),
            Action::Hang,
            Action::WrongId,
        ];
        for action in steps {
            let step = Step { stderr: b"boom\n".to_vec(), action: action.clone(), wait: false };
            let f = w.call::<_, Value>(&step).expect_err("a failure");
            failures.push((format!("{action:?}"), f));
        }
        let missing = Worker::spawn(WorkerSpec::new("/nonexistent/worker").state_dir(None));
        failures.push(("Spawn".into(), missing.expect_err("no such program")));
        let sites = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = sites.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info.location().map(|l| (l.file().to_string(), l.line())).unwrap();
            seen.lock().unwrap().push(at);
        }));
        let mut messages = Vec::new();
        for (name, f) in failures {
            let expected = f.to_string();
            let payload =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.fail())).unwrap_err();
            let message = payload.downcast_ref::<String>().cloned().unwrap_or_default();
            assert_eq!(message, expected, "{name}");
            messages.push(name);
        }
        std::panic::set_hook(previous);
        let sites = sites.lock().unwrap().clone();
        let distinct: HashSet<_> = sites.iter().collect();
        assert_eq!(distinct.len(), sites.len(), "sites {sites:?} for {messages:?}");
        assert!(sites.iter().all(|(file, _)| file.contains("worker")), "{sites:?}");
    }

    /// A worker that dies at once on start, every time: each call reports the exit of the
    /// process it was sent to, never an earlier one's.
    fn dies_on_start(_seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path())
            .env(Env::clear().set("SCRIPT_STARTUP", "die").set("LLVM_PROFILE_FILE", "/dev/null"));
        let mut w = Worker::spawn(spec).unwrap();
        for call in 0..40 {
            let step = Step { stderr: Vec::new(), action: Action::Reply(0), wait: false };
            let f = w.call::<_, Value>(&step).expect_err("it dies");
            let spawns = w.stats().spawns;
            let expected = Exit::Code(exit_code_of(spawns));
            assert!(
                matches!(f.kind, FailureKind::Crashed { exit } if exit == expected),
                "call {call}: {f} (after {spawns} spawns, expected {expected})"
            );
            assert_eq!(f.served, 0, "call {call}");
            if call % 8 == 0 {
                // Let it die before the next call too, the other order.
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let spawned = fs::read_to_string(dir.path().join("spawns")).unwrap();
        assert_eq!(spawned.trim().parse::<u64>().unwrap(), w.stats().spawns);
        assert!(w.stats().spawns >= 40 && w.stats().failures == 40, "{:?}", w.stats());
    }

    /// SIGKILL of a parent whose worker hangs kills the worker (the parent-death signal),
    /// and the next spawn finds the record of a gone worker and deletes it, unreported.
    fn parent_killed(_seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args(["--hanging-parent"])
            .arg(dir.path())
            .env_remove(SECRET)
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let mut parts = line.split_whitespace().map(|p| p.parse::<u64>().unwrap());
        let (pid, start) = (parts.next().unwrap() as u32, parts.next().unwrap());
        let records = dir.path().join("workers");
        assert!(records.join(pid.to_string()).exists(), "the live worker is recorded");
        // The parent is our unreaped child: its pid is still its own.
        parent.kill().unwrap();
        let status = parent.wait().unwrap();
        assert!(!status.success());
        wait_until_gone(pid, start).unwrap();
        let w = Worker::spawn(spec(dir.path())).unwrap();
        assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
        assert!(!records.join(pid.to_string()).exists(), "the gone worker's record is deleted");
    }

    /// `EveryN` and `EveryCase` replace the worker on schedule, each stop graceful; the
    /// default keeps it.
    fn restarts(_seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let echo = Step { stderr: Vec::new(), action: Action::Echo, wait: false };
        for (restart, calls, spawns) in [
            (Restart::AfterWorkerFailure, 7, 1),
            (Restart::EveryN(3), 7, 3),
            (Restart::EveryCase, 4, 4),
        ] {
            let mut w = Worker::spawn(spec(dir.path()).restart(restart)).unwrap();
            for n in 0..calls {
                let got: Value = w.call(&echo).unwrap();
                assert_eq!(got, serde_json::to_value(&echo).unwrap(), "{restart:?} call {n}");
            }
            assert_eq!(w.stats().spawns, spawns, "{restart:?}");
            // Every replacement was a clean exit on EOF: nothing noted.
            assert!(w.warnings().is_empty(), "{restart:?}: {:?}", w.warnings());
            assert_eq!(w.stop(), Some(Stopped { exit: Exit::Code(0), killed: false }));
            assert_eq!(w.stop(), None);
        }
        // A replacement that is not clean is noted: a worker that keeps running after its
        // stdin closes, and one that died after its reply.
        let mut w = Worker::spawn(spec(dir.path()).restart(Restart::EveryCase)).unwrap();
        let ignore = Step { stderr: Vec::new(), action: Action::IgnoreEof(1), wait: false };
        let _: Value = w.call(&ignore).unwrap();
        let _: Value = w.call(&echo).unwrap();
        assert!(
            w.warnings().len() == 1 && w.warnings()[0].contains("was killed"),
            "{:?}",
            w.warnings()
        );
        let crash = Step {
            stderr: Vec::new(),
            action: Action::ReplyThenCrash(1, libc::SIGSEGV),
            wait: false,
        };
        let _: Value = w.call(&crash).unwrap();
        wait_until_dead(w.pid().unwrap()).unwrap();
        let _: Value = w.call(&echo).unwrap();
        assert!(
            w.warnings().len() == 2 && w.warnings()[1].contains("SIGSEGV"),
            "{:?}",
            w.warnings()
        );
        drop(w);
        // A stopped worker starts again at the next call.
        let mut w = Worker::spawn(spec(dir.path())).unwrap();
        w.recycle();
        let five = Step { stderr: Vec::new(), action: Action::Reply(5), wait: false };
        let got: i64 = w.call(&five).unwrap();
        assert_eq!((got, w.stats().spawns), (5, 2));
        // No record outlives its worker.
        drop(w);
        let left: Vec<_> = fs::read_dir(dir.path().join("workers")).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A worker that dies, writes a stray line or closes its stdout right after replying
    /// to one input gives the same verdict whether the property is fast (it lands with the
    /// next request in flight) or slow (it lands between requests): no other input is
    /// blamed, and it is noted.
    fn death_after_reply(seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        /// What the worker does after replying to 7.
        type Late = fn(i64) -> Action;
        let kinds: [(&str, Late, u64); 3] = [
            ("crash", |x| Action::ReplyThenCrash(x, libc::SIGSEGV), 6),
            ("stray", Action::ReplyThenStray, 6),
            // A closed stdout with a request in flight costs the call's whole limit.
            ("close", Action::ReplyThenClose, 3),
        ];
        for (kind, late, runs) in kinds {
            for slow in [false, true] {
                // Runs in which a 7 was followed by another call, so its death or stray
                // output had a call to be noticed by: a seed may draw no 7 at all.
                let mut exercised = 0;
                for run in 0..runs {
                    let mut w = Worker::spawn(spec(dir.path())).unwrap();
                    let config = Config::default().seed(seed ^ run).tests(40).no_regressions();
                    // (notes so far, whether the last call was a 7, 7s followed by a call)
                    let state = std::sync::Arc::new(std::sync::Mutex::new((0usize, false, 0usize)));
                    let seen = state.clone();
                    let report = check(&config, gens::int(0i64..=9), move |x| {
                        let action = if x == 7 { late(x) } else { Action::Reply(x) };
                        let step = Step { stderr: Vec::new(), action, wait: false };
                        let got: i64 = w.call(&step).unwrap_or_else(|f| f.fail());
                        if slow {
                            std::thread::sleep(LATE * 3);
                        }
                        let mut seen = seen.lock().unwrap();
                        seen.2 += usize::from(seen.1);
                        *seen = (w.warnings().len(), x == 7, seen.2);
                        got == x
                    });
                    let at = format!("{kind}, slow {slow}, run {run}");
                    assert!(report.failure.is_none(), "{at}: {report}");
                    let (noted, _, followed) = *state.lock().unwrap();
                    if followed > 0 {
                        exercised += 1;
                        assert!(noted >= 1, "{at}: {followed} late actions, nothing noted");
                    }
                }
                assert!(exercised > 0, "{kind}, slow {slow}: no run drew a 7 before its last call");
            }
        }
    }

    /// A worker that closes its stdout without replying is given a second to exit, not
    /// the call's whole limit, on a fresh worker and on a warm one (whose request goes
    /// again to a fresh worker); a reply with the request's id and no output is blamed at
    /// once, warm or not.
    fn cannot_reply(_seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Worker::spawn(spec(dir.path()).timeout(Duration::from_secs(30))).unwrap();
        let step = |action| Step { stderr: Vec::new(), action, wait: false };
        let t = Instant::now();
        let f = w.call::<_, Value>(&step(Action::CloseStdout)).unwrap_err();
        let detail = format!("{:?}", f.kind);
        assert!(detail.contains("closed its stdout without replying"), "{detail}");
        assert!(detail.contains("had not exited 1000 ms later"), "{detail}");
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        let _: i64 = w.call(&step(Action::Reply(1))).unwrap();
        let t = Instant::now();
        let f = w.call::<_, Value>(&step(Action::CloseStdout)).unwrap_err();
        assert!(matches!(f.kind, FailureKind::Protocol { .. }), "{f}");
        assert_eq!((f.request, f.served), (4, 0), "{f}");
        assert!(t.elapsed() < Duration::from_secs(8), "waited {:?}", t.elapsed());
        let _: i64 = w.call(&step(Action::Reply(1))).unwrap();
        let spawns = w.stats().spawns;
        let f = w.call::<_, Value>(&step(Action::NoOutput)).unwrap_err();
        assert_eq!((f.request, f.served, w.stats().spawns), (6, 1, spawns), "{f}");
        assert!(w.warnings().is_empty(), "{:?}", w.warnings());
    }

    /// A relative program run from a relative working directory starts.
    fn relative_paths(_seed: u64) {
        // From inside a scratch directory (this process is single-threaded here).
        let home = std::env::current_dir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::env::set_current_dir(scratch.path()).unwrap();
        let dir = tempfile::tempdir_in(".").unwrap();
        let name = dir.path().file_name().unwrap().to_owned();
        let script = PathBuf::from(&name).join("w.sh");
        fs::write(
            &script,
            "#!/bin/sh\nread line; id=${line#'{\"id\":'}; id=${id%%,*}; printf '{\"id\":%s,\"output\":1}\\n' \"$id\"\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(&script, perms).unwrap();
        let spec = WorkerSpec::new("./w.sh")
            .cwd(&name)
            .state_dir(Some(PathBuf::from(&name).join("workers")));
        let mut w = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
        let got: i64 = w.call(&0).unwrap_or_else(|f| panic!("{f}"));
        // The records stay where they were put, though the working directory changes.
        std::env::set_current_dir(&home).unwrap();
        drop(w);
        assert_eq!(got, 1);
        let records = scratch.path().join(&name).join("workers");
        assert_eq!(fs::read_dir(records).unwrap().count(), 0, "the record is removed");
        // Without a working directory, the spawn-time one is pinned: a restart after this
        // process moves runs the same program from the same place.
        std::env::set_current_dir(scratch.path().join(&name)).unwrap();
        let mut w = Worker::spawn(WorkerSpec::new("./w.sh").state_dir(None))
            .unwrap_or_else(|f| panic!("{f}"));
        std::env::set_current_dir(&home).unwrap();
        w.recycle();
        let got: i64 = w.call(&0).unwrap_or_else(|f| panic!("after a move: {f}"));
        assert_eq!(got, 1);
        assert_eq!(w.stats().spawns, 2);
        // From a working directory that is gone: absolute paths still start a worker (the
        // default relative state directory is only dropped); paths that need it do not.
        let program = scratch.path().join(&name).join("w.sh");
        let doomed = tempfile::tempdir().unwrap();
        std::env::set_current_dir(doomed.path()).unwrap();
        fs::remove_dir(doomed.path()).unwrap();
        let absolute = WorkerSpec::new(&program).cwd(scratch.path());
        let started = Worker::spawn(absolute).map(|mut w| w.call::<_, i64>(&0));
        let relative = Worker::spawn(WorkerSpec::new(&program)).map(|_| ());
        std::env::set_current_dir(&home).unwrap();
        assert_eq!(started.unwrap_or_else(|f| panic!("{f}")).unwrap_or_else(|f| panic!("{f}")), 1);
        let f = relative.expect_err("no working directory to pin");
        assert!(matches!(f.kind, FailureKind::Spawn(_)), "{f}");
    }

    /// The seed a worker receives is `seed_of` the input, and does not depend on a
    /// `HashMap`'s order; a `HashSet`'s order does change it.
    fn seeds(seed: u64) {
        let config = Config::default().seed(seed).tests(200).no_regressions();
        let key = gens::string_len(gens::ascii_char(), 0..=4);
        let entries = gens::vec((key, gens::int(-9i64..=9)));
        check(&config, entries, |entries| {
            // One map's entries, inserted in two orders into maps with their own hash keys.
            let unique: std::collections::BTreeMap<_, _> = entries.into_iter().collect();
            let entries: Vec<(String, i64)> = unique.into_iter().collect();
            let forward: HashMap<String, i64> = entries.iter().cloned().collect();
            let backward: HashMap<String, i64> = entries.iter().rev().cloned().collect();
            seed_of(&forward).unwrap() == seed_of(&backward).unwrap()
        })
        .assert_passed();
        // What the worker receives is that seed.
        let dir = tempfile::tempdir().unwrap();
        let mut w = Worker::spawn(spec(dir.path())).unwrap();
        let step = Step { stderr: vec![1, 2], action: Action::Seed, wait: false };
        let got: u64 = w.call(&step).unwrap();
        assert_eq!(got, seed_of(&step).unwrap());
        // A HashSet serializes in hash order: some two equal sets get different seeds.
        let items: BTreeSet<u32> = (0..32).collect();
        let seeds: HashSet<u64> = (0..64)
            .map(|_| seed_of(&items.iter().copied().collect::<HashSet<u32>>()).unwrap())
            .collect();
        assert!(seeds.len() > 1, "64 HashSets of 32 items all serialized in one order");
        assert_eq!(seed_of(&items).unwrap(), seed_of(&items.clone()).unwrap());
    }

    /// Through `check`, a worker failure shrinks only into the same kind: the shrunk
    /// counterexample fails at the original's site.
    fn shrinks(seed: u64) {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Worker::spawn(spec(dir.path())).unwrap();
        let kinds = gens::vec(gens::int(0u8..=3)).len(1..=6);
        let config =
            Config::default().seed(seed).tests(100).no_regressions().name("worker_shrinks");
        let report = check(&config, kinds, move |codes| {
            for code in codes {
                let action = match code {
                    0 | 1 => Action::Reply(i64::from(code)),
                    2 => Action::Signal(libc::SIGSEGV),
                    _ => Action::Exit(3),
                };
                let step = Step { stderr: Vec::new(), action, wait: false };
                let _: Value = w.call(&step).unwrap_or_else(|f| f.fail());
            }
        });
        let failure = report.failure.as_ref().expect("a failure");
        let original: Vec<u8> = serde_json::from_str(&failure.original.debug).unwrap();
        let first = original.iter().find(|&&c| c >= 2).copied().unwrap();
        let message = failure.message.clone().unwrap_or_default();
        let want = if first == 2 { "was killed by SIGSEGV" } else { "exited with code 3" };
        assert!(
            message.contains(want),
            "original {original:?} shrank to a different failure: {report}"
        );
        let shrunk = failure.counterexample();
        assert!(!failure.flaky, "{report}");
        let shrunk: Vec<u8> = serde_json::from_str(&shrunk.debug).unwrap();
        assert_eq!(shrunk, vec![first], "{report}");
    }
}
