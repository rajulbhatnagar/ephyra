// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The LLVM child coverage source: a worker built with LLVM coverage
//! instrumentation in continuous mode keeps its counters in a profile file
//! as it runs, and this source reads them from the file before and after
//! each input. The child runs no ephyra code.
//!
//! The worker sets `LLVM_PROFILE_FILE` to `<dir>/w-%p%c.profraw` in a fresh
//! directory of its own, so each worker process writes `w-<pid>.profraw`
//! (`%c` is continuous mode). The source reads the data records from the
//! first process's file (their raw profile version must be one of
//! [`profraw::VERSIONS`]), the regions and names from the binary given to
//! `WorkerSpec::llvm_coverage`, and then only the counters of the run's
//! selection (its window) from each process's file. A process's file is read
//! a last time and deleted when the next one starts, and the directory is
//! removed when the worker is dropped.
//!
//! What is credited to whom:
//!
//! - What a process ran before its first request (its startup) is the run's.
//! - What it ran during an input is the input's, including what a process
//!   that crashed on it ran: its counters stay in the file.
//! - A process started during an input (after a crash, or by the restart
//!   policy) starts with its startup already run: its counters are taken
//!   relative to the startup of the first process, which is the same for the
//!   same binary unless the startup depends on something that changes.
//! - A process whose profile cannot be read makes every input it served
//!   missing, with the reason.

use std::{
    collections::BTreeMap,
    fs::File,
    io,
    ops::Range,
    os::unix::fs::{
        FileExt,
        MetadataExt,
        OpenOptionsExt,
    },
    path::{
        Path,
        PathBuf,
    },
    sync::{
        Arc,
        Mutex,
        MutexGuard,
        atomic::{
            AtomicU64,
            Ordering,
        },
    },
    time::{
        Duration,
        Instant,
    },
};

use super::{
    mapping,
    model::{
        Delta,
        Function,
        Model,
        SourceMap,
    },
    names,
    profraw::{
        self,
        Header,
        Record,
        Unread,
    },
    source::{
        CaseCoverage,
        CoverageSource,
        SourceInfo,
    },
};

/// How long the source waits for a process that has not been sent a request
/// to have written its profile.
const PROFILE_WAIT: Duration = Duration::from_secs(2);
/// How long the first process's startup counters may take to settle.
const SETTLE: Duration = Duration::from_millis(50);

type Reader = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// A coverage source over the continuous-mode profile files of a worker's
/// processes. See the [module documentation](self).
pub(crate) struct LlvmChild {
    binary: PathBuf,
    dir: PathBuf,
    state: Mutex<State>,
    reader: Mutex<Option<Reader>>,
}

impl std::fmt::Debug for LlvmChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlvmChild")
            .field("binary", &self.binary)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// One worker process and its profile.
struct Proc {
    pid: u32,
    /// The profile, open once it was complete.
    file: Option<File>,
    header: Option<Header>,
    /// A request was sent to it.
    requested: bool,
    /// A request was sent to it and not answered.
    in_flight: bool,
    /// Its counters over the read range when last read.
    seen: Option<Vec<u64>>,
    /// Why its profile can no longer be read.
    lost: Option<String>,
}

impl Proc {
    fn new(pid: u32) -> Proc {
        Proc {
            pid,
            file: None,
            header: None,
            requested: false,
            in_flight: false,
            seen: None,
            lost: None,
        }
    }
}

struct State {
    model: Arc<Model>,
    /// The first readable profile's header and records, which every later
    /// process's must match.
    layout: Option<(Header, Vec<Record>)>,
    /// Why no profile of this binary can be read (the raw profile version,
    /// say): every input is missing.
    refused: Option<String>,
    /// The counters read: the run's window, else the whole section once known.
    range: Range<usize>,
    process: Option<Proc>,
    /// The first process's counters after its startup, over the range then.
    startup: Option<(Range<usize>, Vec<u64>)>,
    /// Growth during requests not yet handed out, by counter: the input's.
    pending: BTreeMap<usize, u64>,
    /// Growth outside requests (a process's startup) not yet handed out: the
    /// run's.
    outside: BTreeMap<usize, u64>,
    /// Why the current input's coverage is missing.
    missing: Option<String>,
    notes: Vec<String>,
}

impl LlvmChild {
    /// A source for workers running `binary`, with a fresh profile directory
    /// of its own (mode 0700) under the system's temporary directory.
    pub(crate) fn new(binary: PathBuf) -> io::Result<LlvmChild> {
        let dir = fresh_dir(&std::env::temp_dir())?;
        let state = State {
            model: Arc::new(Model::new(Vec::new(), Some(SourceMap::default()))),
            layout: None,
            refused: None,
            range: 0..0,
            process: None,
            startup: None,
            pending: BTreeMap::new(),
            outside: BTreeMap::new(),
            missing: None,
            notes: Vec::new(),
        };
        Ok(LlvmChild { binary, dir, state: Mutex::new(state), reader: Mutex::new(None) })
    }

    /// The `LLVM_PROFILE_FILE` a worker process runs with.
    pub(crate) fn profile_pattern(&self) -> PathBuf {
        self.dir.join("w-%p%c.profraw")
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A worker process is about to start: the one before it is gone, so its
    /// profile is read a last time and deleted (before a new process could
    /// take its pid, and so its file name).
    pub(crate) fn starting(&self) {
        let mut state = self.lock();
        self.retire(&mut state);
    }

    /// A worker process started, with this pid.
    pub(crate) fn started(&self, pid: u32) {
        self.lock().process = Some(Proc::new(pid));
    }

    /// A request is about to be sent to the current worker process.
    pub(crate) fn sending(&self) {
        let mut state = self.lock();
        // The startup of the first process, before its first request, is what
        // later processes are taken relative to: read it now if it was not.
        if state.startup.is_none()
            && state.process.as_ref().is_some_and(|p| !p.requested && p.seen.is_none())
        {
            self.read(&mut state, true, false);
        }
        if let Some(p) = state.process.as_mut() {
            p.requested = true;
            p.in_flight = true;
        }
    }

    /// The current worker process answered the request it was sent.
    pub(crate) fn replied(&self) {
        if let Some(p) = self.lock().process.as_mut() {
            p.in_flight = false;
        }
    }

    /// The worker is gone for good: the last process's profile is read and
    /// deleted, and so is the directory.
    pub(crate) fn stopped(&self) {
        let mut state = self.lock();
        self.retire(&mut state);
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Install the reader of file contents for the grid.
    pub(crate) fn set_reader(&self, reader: Reader) {
        *self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reader);
    }

    fn path_of(&self, pid: u32) -> PathBuf {
        self.dir.join(format!("w-{pid}.profraw"))
    }

    /// Read the current process a last time, delete its profile and forget it.
    /// What it ran since it was last read is the input's if it died with a
    /// request in flight, else the run's (it ran after its last reply: an exit,
    /// a thread).
    fn retire(&self, state: &mut State) {
        let Some(p) = &state.process else {
            return;
        };
        let after_reply = !p.in_flight;
        self.read(state, false, after_reply);
        if let Some(p) = state.process.take() {
            let _ = std::fs::remove_file(self.path_of(p.pid));
        }
    }

    /// Open the current process's profile once it is complete, waiting for it
    /// when `wait`; the first one makes the model.
    fn open(&self, state: &mut State, wait: bool) -> Result<(), Unread> {
        let Some(p) = state.process.as_ref() else {
            return Ok(());
        };
        if p.file.is_some() {
            return Ok(());
        }
        let path = self.path_of(p.pid);
        let deadline = Instant::now() + PROFILE_WAIT;
        let (file, header, records) = loop {
            match read_profile(&path) {
                Ok(read) => break read,
                Err(Unread::Incomplete(why)) if wait && Instant::now() < deadline => {
                    let _ = why;
                    std::thread::sleep(Duration::from_millis(1));
                },
                Err(unread) => return Err(unread),
            }
        };
        match &state.layout {
            None => {
                state.model = Arc::new(self.build_model(&records, &mut state.notes));
                state.range = 0..header.counters as usize;
                state.layout = Some((header, records));
            },
            Some((first, first_records)) => {
                let same = first.layout == header.layout
                    && first.records == header.records
                    && first.counters == header.counters
                    && *first_records == records;
                if !same {
                    return Err(Unread::Refused(format!(
                        "the profile of worker process {} does not list the functions the \
                         first one did: is it the same binary?",
                        p.pid
                    )));
                }
            },
        }
        let p = state.process.as_mut().expect("checked above");
        p.file = Some(file);
        p.header = Some(header);
        Ok(())
    }

    /// The model of the functions `records` lists, with names and regions
    /// from the binary.
    fn build_model(&self, records: &[Record], notes: &mut Vec<String>) -> Model {
        let binary = self.binary.display();
        let sections = mapping::read_binary(&self.binary).unwrap_or_else(|why| {
            notes.push(format!(
                "the worker's binary could not be read for its names and regions: {why}"
            ));
            mapping::Sections::default()
        });
        let all_names = sections.names.as_deref().map(names::parse).unwrap_or_default();
        let by_ref = names::by_ref(&all_names);
        let mut records: Vec<&Record> = records.iter().collect();
        records.sort_by_key(|r| r.counters.start);
        let symbols: Vec<String> = records
            .iter()
            .map(|r| {
                by_ref
                    .get(&r.name_ref)
                    .map_or_else(|| format!("<unknown {:#x}>", r.name_ref), |n| n.to_string())
            })
            .collect();
        let keyed: Vec<(u64, u64, &str)> = records
            .iter()
            .zip(&symbols)
            .map(|(r, s)| (r.name_ref, r.func_hash, s.as_str()))
            .collect();
        let readable = names::readable_all(&keyed);
        let functions: Vec<Function> = records
            .iter()
            .zip(symbols)
            .zip(readable)
            .map(|((r, symbol), read)| {
                Function {
                    name: read.name,
                    symbol,
                    base: read.base,
                    path: read.path,
                    key: Some((r.name_ref, r.func_hash)),
                    counters: r.counters.clone(),
                }
            })
            .collect();
        let keys: Vec<(u64, u64)> = records.iter().map(|r| (r.name_ref, r.func_hash)).collect();
        let map = match (sections.covmap, sections.covfun) {
            (Some(covmap), Some(covfun)) => {
                mapping::parse(&covmap, &covfun)
                    .map_err(|why| {
                        notes.push(format!("the coverage mapping of {binary} is corrupt: {why}"));
                    })
                    .ok()
            },
            _ => {
                notes.push(format!(
                    "{binary} carries no coverage mapping: build it with -C instrument-coverage \
                     (clang: -fprofile-instr-generate -fcoverage-mapping)"
                ));
                None
            },
        };
        let map = map.map_or_else(
            || SourceMap::new(Vec::new(), Vec::new(), vec![None; keys.len()]),
            |m| m.into_source_map(&keys),
        );
        let model = Model::new(functions, Some(map));
        let mapped = (0..keys.len()).filter(|&i| model.mapped(i).is_some()).count();
        if !keys.is_empty() && mapped == 0 && notes.is_empty() {
            notes.push(format!(
                "none of the {} functions in the worker's profile is in the coverage mapping of \
                 {binary}: is it the binary the worker runs?",
                keys.len()
            ));
        }
        model
    }

    /// Read the current process's counters over the range and add what grew
    /// since they were last read to what is pending: the input's, or with
    /// `outside`, or when the process was sent no request yet, the run's.
    /// `wait` for its profile when it has none yet.
    fn read(&self, state: &mut State, wait: bool, outside: bool) {
        let Some(p) = state.process.as_ref() else {
            return;
        };
        if p.lost.is_some() || state.refused.is_some() {
            return;
        }
        let requested = p.requested;
        if let Err(unread) = self.open(state, wait && !requested) {
            let why = match unread {
                // Not written yet, and nothing it ran can be lost so far.
                Unread::Incomplete(_) if !requested && !wait => return,
                Unread::Incomplete(why) => {
                    format!(
                        "{why}: was it built with continuous-mode coverage (see `WorkerSpec::llvm_coverage`)?"
                    )
                },
                Unread::Refused(why) if state.layout.is_none() => {
                    let why = format!("the worker's profile is not read: {why}");
                    state.refused = Some(why.clone());
                    state.missing.get_or_insert(why);
                    return;
                },
                Unread::Refused(why) => why,
            };
            self.lose(state, why);
            return;
        }
        let range = state.range.clone();
        if range.is_empty() {
            return;
        }
        let first_read = state.process.as_ref().is_some_and(|p| p.seen.is_none());
        let settle = first_read && !requested && state.startup.is_none();
        let now = match self.counters(state, &range, settle) {
            Ok(now) => now,
            Err(why) => {
                self.lose(state, why);
                return;
            },
        };
        let p = state.process.as_mut().expect("checked above");
        let base = match p.seen.take() {
            Some(seen) => seen,
            None if requested => startup_on(state.startup.as_ref(), &range),
            None => vec![0; range.len()],
        };
        // A process that was sent no request ran only its startup.
        let to = if requested && !outside { &mut state.pending } else { &mut state.outside };
        for (k, (now, base)) in now.iter().zip(&base).enumerate() {
            if now > base {
                let slot = to.entry(range.start + k).or_insert(0);
                *slot = slot.saturating_add(now - base);
            }
        }
        if settle {
            state.startup = Some((range.clone(), now.clone()));
        }
        state.process.as_mut().expect("checked above").seen = Some(now);
    }

    /// The current process's counters over `range`; with `settle`, once two
    /// reads a millisecond apart agree (for at most [`SETTLE`]).
    fn counters(
        &self,
        state: &State,
        range: &Range<usize>,
        settle: bool,
    ) -> Result<Vec<u64>, String> {
        let p = state.process.as_ref().expect("a process");
        let (Some(file), Some(header)) = (&p.file, &p.header) else {
            return Err("its profile is not open".to_string());
        };
        let read = || -> Result<Vec<u64>, String> {
            let mut bytes = vec![0u8; range.len() * 8];
            file.read_exact_at(&mut bytes, header.counter_offset(range.start)).map_err(|e| {
                format!("the profile of worker process {} could not be read: {e}", p.pid)
            })?;
            Ok(bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().expect("8")))
                .collect())
        };
        let mut now = read()?;
        if settle {
            let deadline = Instant::now() + SETTLE;
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                let again = read()?;
                if again == now {
                    break;
                }
                now = again;
            }
        }
        Ok(now)
    }

    /// The current process's profile can no longer be read: the input it is
    /// serving, and any later one it serves, is missing.
    fn lose(&self, state: &mut State, why: String) {
        let p = state.process.as_mut().expect("a process");
        let why = format!("worker process {}: {why}", p.pid);
        p.lost = Some(why.clone());
        state.notes.push(why.clone());
        state.missing.get_or_insert(why);
    }
}

impl Drop for LlvmChild {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `window` inside a section of `counters` counters.
fn clamp(window: &Range<usize>, counters: usize) -> Range<usize> {
    window.start.min(counters)..window.end.min(counters)
}

/// The startup counters over `range`: what the first process had run before
/// its first request, 0 where that is not known.
fn startup_on(startup: Option<&(Range<usize>, Vec<u64>)>, range: &Range<usize>) -> Vec<u64> {
    range
        .clone()
        .map(|i| {
            startup
                .and_then(|(at, values)| i.checked_sub(at.start).and_then(|k| values.get(k)))
                .copied()
                .unwrap_or(0)
        })
        .collect()
}

/// The profile at `path`, when it is complete: opened without following a
/// link and without blocking, a regular file, its header and records read
/// and checked.
fn read_profile(path: &Path) -> Result<(File, Header, Vec<Record>), Unread> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(Unread::Incomplete(format!("{} does not exist", path.display())));
        },
        Err(e) => return Err(Unread::Refused(format!("{}: {e}", path.display()))),
    };
    let meta = file.metadata().map_err(|e| Unread::Refused(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(Unread::Refused(format!("{} is not a regular file", path.display())));
    }
    let len = meta.size();
    let mut head = vec![0u8; profraw::MAX_HEADER.min(len as usize)];
    file.read_exact_at(&mut head, 0).map_err(|e| Unread::Incomplete(e.to_string()))?;
    let header = profraw::header(&head, len)?;
    let start = header.data_offset;
    let mut data = vec![0u8; (header.data_end() - start) as usize];
    file.read_exact_at(&mut data, start).map_err(|e| Unread::Incomplete(e.to_string()))?;
    let records = profraw::records(&header, &data)?;
    Ok((file, header, records))
}

/// A new directory below `parent`, mode 0700, that did not exist before.
fn fresh_dir(parent: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    for _ in 0..16 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("ephyra-llvm-{}-{n}-{nanos:x}", std::process::id()));
        if dir.as_os_str().as_encoded_bytes().contains(&b'%') {
            return Err(io::Error::other(format!(
                "{}: LLVM_PROFILE_FILE would read its `%` as a pattern",
                dir.display()
            )));
        }
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
        }
    }
    Err(io::Error::other("no fresh profile directory could be made"))
}

impl CoverageSource for LlvmChild {
    fn info(&self) -> SourceInfo {
        SourceInfo::new("llvm child (regions)")
    }

    fn model(&self) -> Arc<Model> {
        let mut state = self.lock();
        if state.layout.is_none() {
            self.read(&mut state, true, false);
        }
        Arc::clone(&state.model)
    }

    fn start_run(&self) {
        let mut state = self.lock();
        state.pending.clear();
        state.outside.clear();
        state.missing = None;
        state.notes.clear();
    }

    fn select(&self, window: Range<usize>) {
        let mut state = self.lock();
        // A window over the model before the first profile was read selects
        // nothing yet.
        let Some((header, _)) = &state.layout else {
            return;
        };
        let window = clamp(&window, header.counters as usize);
        if window == state.range {
            return;
        }
        // What grew over the old range is pending; the new one is read from now.
        self.read(&mut state, false, false);
        state.range = window.clone();
        let fresh = state.process.as_ref().is_some_and(|p| p.file.is_some() && p.lost.is_none());
        let now = if fresh { self.counters(&state, &window, false).ok() } else { None };
        if let Some(p) = state.process.as_mut() {
            p.seen = now;
        }
    }

    fn begin_case(&self) -> Delta {
        let mut state = self.lock();
        self.read(&mut state, false, false);
        let mut outside = std::mem::take(&mut state.outside);
        for (counter, n) in std::mem::take(&mut state.pending) {
            let slot = outside.entry(counter).or_insert(0);
            *slot = slot.saturating_add(n);
        }
        let outside = Delta::new(outside);
        state.missing =
            state.refused.clone().or_else(|| state.process.as_ref().and_then(|p| p.lost.clone()));
        outside
    }

    fn end_case(&self) -> CaseCoverage {
        let mut state = self.lock();
        self.read(&mut state, false, false);
        let hits = Delta::new(std::mem::take(&mut state.pending));
        match state.missing.take() {
            Some(why) => CaseCoverage::Missing(why),
            None => CaseCoverage::Hits(hits),
        }
    }

    fn source_text(&self, file: &str) -> Option<String> {
        let reader = self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.as_ref()?(file)
    }

    fn health(&self) -> Vec<String> {
        let state = self.lock();
        state.refused.iter().chain(&state.notes).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{
            Arc,
            OnceLock,
        },
    };

    use {
        super::*,
        crate::worker::{
            Restart,
            Worker,
            WorkerSpec,
        },
    };

    /// The code the child runs, compiled into this test binary too.
    mod classify {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/llvm_child/classify.rs"));
    }

    const INPUTS: [&str; 9] =
        ["", "12", "12345", "a@b", "a@b.com", "http://x", "zzz", "7", "x@y.com"];

    /// The child, built once with rustc (as the RFC's spike built it): its path, or
    /// `None` (with a notice) when rustc cannot build an instrumented binary here.
    fn child() -> Option<&'static PathBuf> {
        static CHILD: OnceLock<Option<(tempfile::TempDir, PathBuf)>> = OnceLock::new();
        CHILD.get_or_init(|| build(None)).as_ref().map(|(_, path)| path)
    }

    /// Build the child with rustc, or with the rustup toolchain `toolchain`.
    fn build(toolchain: Option<&str>) -> Option<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let out = dir.path().join("child");
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/llvm_child/child.rs");
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let mut command = std::process::Command::new(&rustc);
        if let Some(toolchain) = toolchain {
            command.arg(format!("+{toolchain}")).env_remove("RUSTUP_TOOLCHAIN");
        }
        // The flags of this test binary's profile, so the code is the same.
        let built = command
            .args(["--edition", "2024", "-C", "instrument-coverage"])
            .args(["-C", "llvm-args=-runtime-counter-relocation"])
            .args(["-C", "opt-level=0", "-C", "debug-assertions=on"])
            .args(["-C", "overflow-checks=on", "-o"])
            .arg(&out)
            .arg(source)
            .env_remove("RUSTFLAGS")
            .output();
        match built {
            Ok(o) if o.status.success() => Some((dir, out)),
            Ok(o) => {
                eprintln!(
                    "llvm child test skipped: rustc could not build the child: {}",
                    String::from_utf8_lossy(&o.stderr)
                );
                None
            },
            Err(e) => {
                eprintln!("llvm child test skipped: no rustc ({rustc:?}): {e}");
                None
            },
        }
    }

    /// The raw profile version the current process of `source` wrote.
    fn version(source: &LlvmChild) -> Option<u64> {
        source.lock().layout.as_ref().map(|(h, _)| h.layout.version)
    }

    /// The child built by each toolchain `EPHYRA_TEST_LLVM_TOOLCHAINS` names
    /// (comma-separated rustup toolchains: `1.88` writes version 10, with LLVM 20)
    /// runs, for each input, what the code says, and the same in fresh processes.
    /// Nothing to do without the variable.
    #[test]
    fn other_llvm_versions_read_the_same() {
        let toolchains = std::env::var("EPHYRA_TEST_LLVM_TOOLCHAINS").unwrap_or_default();
        for toolchain in toolchains.split(',').filter(|t| !t.is_empty()) {
            let (_dir, other) = build(Some(toolchain)).expect("the toolchain builds the child");
            let (mut warm, source) = spawn(&other, Restart::AfterWorkerFailure);
            let model = source.model();
            let deltas = cases(&mut warm, &*source, &INPUTS);
            check_against_code(&model, &deltas, toolchain);
            let (mut fresh, fresh_source) = spawn(&other, Restart::EveryCase);
            assert_eq!(cases(&mut fresh, &*fresh_source, &INPUTS), deltas, "{toolchain}");
            eprintln!(
                "llvm child: {toolchain} wrote raw profile version {:?}; {} inputs read as the \
                 code says, warm and in fresh processes",
                warm.llvm_source().as_deref().and_then(version),
                INPUTS.len()
            );
        }
    }

    fn spawn(child: &PathBuf, restart: Restart) -> (Worker, Arc<dyn CoverageSource>) {
        let spec = WorkerSpec::new(child).llvm_coverage(child).state_dir(None).restart(restart);
        let worker = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
        let source = worker.coverage_source().0;
        source.start_run();
        (worker, source)
    }

    fn request(input: &str) -> String {
        format!("{input:?}")
    }

    /// Line counts of `delta` in the function whose name ends with `name`, by line of
    /// `classify.rs` (the only file the function's regions are in).
    fn lines(model: &Model, delta: &Delta, name: &str) -> BTreeMap<u32, u64> {
        let (i, f) = model
            .functions()
            .iter()
            .enumerate()
            .find(|(_, f)| f.name.ends_with(name))
            .unwrap_or_else(|| panic!("no function {name}"));
        let mapped = model.mapped(i).expect("mapped");
        let mut values = Vec::new();
        if !delta.fill(&f.counters, &mut values) {
            return BTreeMap::new();
        }
        let files = model.map().unwrap().files();
        mapped
            .line_counts(&values)
            .into_iter()
            .filter(|((file, _), count)| files[*file].ends_with("classify.rs") && *count > 0)
            .map(|((_, line), count)| (line, count))
            .collect()
    }

    /// The code regions of `classify.rs` in the function named `name`, as
    /// `(first line, last line, count)`, in `delta`.
    fn regions(model: &Model, delta: &Delta, name: &str) -> Vec<(u32, u32, u64)> {
        let (i, f) =
            model.functions().iter().enumerate().find(|(_, f)| f.name.ends_with(name)).unwrap();
        let mapped = model.mapped(i).expect("mapped");
        let files = model.map().unwrap().files();
        let mut values = Vec::new();
        if !delta.fill(&f.counters, &mut values) {
            values = vec![0; f.counters.len()];
        }
        mapped
            .regions
            .iter()
            .filter(|r| {
                r.kind == super::super::model::Kind::Code && files[r.file].ends_with("classify.rs")
            })
            .map(|r| (r.start_line, r.end_line, mapped.eval(r.counter, &values)))
            .collect()
    }

    /// What the code of `classify.rs` says each input runs, whatever regions the
    /// compiler drew: line 11 runs for the empty input only, the arm that returns
    /// the input's class runs, and a region over line 16 counts the digits.
    fn check_against_code(model: &Model, deltas: &[Delta], what: &str) {
        for (input, delta) in INPUTS.iter().zip(deltas) {
            let regions = regions(model, delta, "classify::classify");
            let runs = |line: u32| regions.iter().any(|&(a, b, n)| a <= line && line <= b && n > 0);
            let starts = |line: u32| regions.iter().any(|&(a, _, n)| a == line && n > 0);
            assert_eq!(runs(11), input.is_empty(), "{what} {input:?} {regions:?}");
            let arm = match classify::classify(input) {
                "empty" => 11,
                "num" | "bignum" => 20,
                "email" | "email.com" => 22,
                "url" => 24,
                _ => 26,
            };
            assert!(starts(arm), "{what} {input:?}: line {arm} in {regions:?}");
            let digits = input.chars().filter(char::is_ascii_digit).count() as u64;
            if digits > 0 {
                assert!(
                    regions.iter().any(|&(a, b, n)| a <= 16 && 16 <= b && n == digits),
                    "{what} {input:?}: {digits} digits in {regions:?}"
                );
            }
        }
    }

    /// Run every input as one bracketed case: the deltas.
    fn cases(worker: &mut Worker, source: &dyn CoverageSource, inputs: &[&str]) -> Vec<Delta> {
        inputs
            .iter()
            .map(|input| {
                source.begin_case();
                worker.call_line(&request(input)).unwrap_or_else(|f| panic!("{f}"));
                match source.end_case() {
                    CaseCoverage::Hits(delta) => delta,
                    CaseCoverage::Missing(why) => panic!("{input:?}: missing: {why}"),
                }
            })
            .collect()
    }

    /// The child's per-input coverage of `classify` is what the same code runs
    /// in-process (when this test binary is instrumented), line by line with counts;
    /// it does not depend on the window read, nor on whether each input runs in a
    /// fresh process, and an input during which the worker crashed keeps what it
    /// ran without blaming the next input for anything.
    #[test]
    fn per_input_deltas_match_an_in_process_run() {
        let Some(child) = child() else {
            return;
        };
        let (mut worker, source) = spawn(child, Restart::AfterWorkerFailure);
        let model = source.model();
        assert!(model.functions().iter().any(|f| f.name.ends_with("classify::classify")));
        let warm = cases(&mut worker, &*source, &INPUTS);
        let warm_lines: Vec<_> =
            warm.iter().map(|d| lines(&model, d, "classify::classify")).collect();
        for (input, l) in INPUTS.iter().zip(&warm_lines) {
            assert!(!l.is_empty(), "{input:?} ran no line of classify");
        }
        // Inputs of different shapes run different lines, and the loop counts.
        assert_ne!(warm_lines[1], warm_lines[2]);
        assert_ne!(warm_lines[3], warm_lines[4]);

        #[cfg(ephyra_instrumented)]
        {
            let here = crate::coverage::in_process::model().expect("the in-process model");
            let f = here
                .functions()
                .iter()
                .find(|f| f.name.ends_with("tests::classify::classify"))
                .expect("classify is instrumented here");
            for (input, child_lines) in INPUTS.iter().zip(&warm_lines) {
                let before = crate::coverage::counters::snapshot_range(&f.counters).unwrap();
                std::hint::black_box(classify::classify(std::hint::black_box(input)));
                let after = crate::coverage::counters::snapshot_range(&f.counters).unwrap();
                let delta = before.delta(&after);
                assert_eq!(
                    &lines(&here, &delta, "tests::classify::classify"),
                    child_lines,
                    "{input:?}: the child's lines of classify, and this process's"
                );
            }
            eprintln!("llvm child: {} inputs match an in-process run", INPUTS.len());
        }
        #[cfg(not(ephyra_instrumented))]
        {
            // Without counters of its own, the test checks the lines against the code.
            check_against_code(&model, &warm, "this rustc's child:");
            eprintln!("llvm child: not instrumented, so no in-process comparison");
        }

        // A window over classify alone reads the same counts for it.
        let at = model.functions().iter().position(|f| f.name.ends_with("classify::classify"));
        let window = model.functions()[at.unwrap()].counters.clone();
        source.select(window.clone());
        let narrow = cases(&mut worker, &*source, &INPUTS);
        for ((n, w), input) in narrow.iter().zip(&warm).zip(INPUTS) {
            assert_eq!(n, &w.within(&window), "{input:?}");
        }
        source.select(0..usize::MAX);

        // A fresh process per input: the same deltas, startup and exit excluded.
        let (mut fresh, fresh_source) = spawn(child, Restart::EveryCase);
        let every = cases(&mut fresh, &*fresh_source, &INPUTS);
        for ((e, w), input) in every.iter().zip(&warm).zip(INPUTS) {
            assert_eq!(e, w, "{input:?}: in a fresh process, and in a warm one");
        }

        // A crash: the input keeps what it ran, the next one is as if it never was.
        source.begin_case();
        let crashed = worker.call_line(&request("crash")).expect_err("the child aborts");
        assert!(crashed.to_string().contains("SIGABRT"), "{crashed}");
        let CaseCoverage::Hits(crash) = source.end_case() else { panic!("crash coverage lost") };
        assert!(!crash.is_empty(), "the crashing input's counters survive it");
        // The fresh process's startup is not in the first input after the crash: its
        // deltas are those of the same inputs once it is warm (request ids, which the
        // child parses, are two digits long in both passes, one digit in `warm`).
        let after = cases(&mut worker, &*source, &INPUTS);
        let again = cases(&mut worker, &*source, &INPUTS);
        assert_eq!(after, again, "after a crash, each input's delta is what it is warm");
        for ((a, w), input) in after.iter().zip(&warm).zip(INPUTS) {
            assert_eq!(a.within(&window), w.within(&window), "{input:?}");
        }
    }

    /// A run over the child reports its regions: the source, its counts, no missing
    /// input, a target in the child's code reached, and fault localization ranking
    /// the child's function over passing and failing inputs.
    #[test]
    fn a_run_reports_the_childs_regions() {
        let Some(child) = child() else {
            return;
        };
        let spec = WorkerSpec::new(child).llvm_coverage(child).state_dir(None);
        let mut worker = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
        let mut config = crate::Config::default()
            .seed(5)
            .tests(300)
            .no_regressions()
            .name("llvm_child")
            .coverage_source(worker.coverage_source())
            .observer(worker.observer());
        config.coverage.targets_file = None;
        config.coverage.filter = "child::classify".to_string();
        config.coverage.targets = vec![crate::config::CoverageTarget::new("classify.rs", 20..=20)];
        let chars = crate::gens::pick_from("1@.comhtpa".chars().collect());
        let report = crate::check(&config, crate::gens::string_len(chars, 0..=8), move |s: String| {
            let out: String = worker.call(&s).unwrap_or_else(|f| f.fail());
            assert_ne!(out, "email", "{s:?}");
        });
        let text = report.to_string();
        assert_eq!(report.status, crate::Status::Failed, "{text}");
        let coverage = report.coverage.as_ref().expect("coverage");
        assert_eq!(coverage.source, "llvm child (regions)", "{text}");
        assert!(coverage.has_counts, "{text}");
        assert_eq!(coverage.missing, Some(0), "{text}");
        assert!(text.contains("  coverage source: llvm child (regions)\n"), "{text}");
        assert_eq!(coverage.functions_total, 1, "the filter selects classify: {text}");
        assert!(coverage.targets[0].hits > 0, "{text}");
        let locate = report.locate.as_ref().expect("fault localization");
        let top = &locate.suspects[0];
        assert!(top.function.ends_with("classify::classify") && top.file.ends_with("classify.rs"));
        assert!(top.start_line <= 22 && 22 <= top.end_line && top.ef > 0, "{text}");
    }

    /// Coverage between bracketed inputs is the run's: what an unbracketed call ran
    /// comes back from `begin_case`, and is not in the next input's delta.
    #[test]
    fn unbracketed_calls_are_the_runs() {
        let Some(child) = child() else {
            return;
        };
        let (mut worker, source) = spawn(child, Restart::AfterWorkerFailure);
        let model = source.model();
        let alone = cases(&mut worker, &*source, &["zzz"]).remove(0);
        source.begin_case();
        source.end_case();
        worker.call_line(&request("12345")).unwrap();
        let outside = source.begin_case();
        assert!(!lines(&model, &outside, "classify::classify").is_empty());
        worker.call_line(&request("zzz")).unwrap();
        let CaseCoverage::Hits(delta) = source.end_case() else { panic!() };
        assert_eq!(delta, alone);
    }

    /// A profile of a version not in the table is refused, with a note, and every
    /// input's coverage is missing; a binary that does not write a profile is lost
    /// the same way.
    #[test]
    fn a_profile_that_cannot_be_read_makes_inputs_missing() {
        let dir = tempfile::tempdir().unwrap();
        let source = LlvmChild::new(dir.path().join("no-such-binary")).unwrap();
        let mut bytes = vec![0u8; 19 * 8];
        bytes[..8].copy_from_slice(&0xff6c_7072_6f66_7281u64.to_le_bytes());
        bytes[8] = 12;
        std::fs::write(source.path_of(1), &bytes).unwrap();
        source.starting();
        source.started(1);
        source.start_run();
        assert!(source.model().functions().is_empty());
        source.begin_case();
        source.sending();
        source.replied();
        let CaseCoverage::Missing(why) = source.end_case() else { panic!("not missing") };
        assert!(why.contains("version 12"), "{why}");
        assert!(source.health().iter().any(|n| n.contains("version 12")));
        // A link where the profile should be is not followed.
        source.starting();
        std::os::unix::fs::symlink("/etc/passwd", source.path_of(2)).unwrap();
        let other = LlvmChild::new(dir.path().join("no-such-binary")).unwrap();
        std::fs::rename(source.path_of(2), other.path_of(2)).unwrap();
        other.started(2);
        other.start_run();
        other.begin_case();
        other.sending();
        let CaseCoverage::Missing(why) = other.end_case() else { panic!("not missing") };
        assert!(why.contains("w-2.profraw") && why.contains("symbolic links"), "{why}");
        let dir_of = other.dir.clone();
        other.stopped();
        assert!(!dir_of.exists(), "the profile directory is removed");
    }
}
