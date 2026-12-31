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
//! a last time and deleted when the next one starts, with any other file in
//! the directory (a grandchild's), and the directory is removed when the
//! worker is dropped.
//!
//! A process's counters are read after each reply once it is idle: blocked
//! reading its standard input, or in any poll, as `/proc/<pid>/syscall`
//! shows (or blocked writing a full stdout or stderr pipe, which only the
//! worker drains). What it runs after a reply, up to that read, is then the
//! request's every time, not depending on how soon the counters are read. A
//! process that is not idle within the worker's startup timeout (at start)
//! or a second (after a reply) is read without waiting from then on, and
//! every process once two were not, or once no process can be seen at all
//! (no access to the file), with a note. A child that waits in another way
//! (a thread parked on a futex) is never seen idle, and one that does more
//! work from an event loop after its reply has it read part way. One
//! blocked writing a full stderr pipe after its reply is read there, and
//! the rest of what it runs after the reply is the next request's.
//!
//! What is credited to whom:
//!
//! - What a process ran before its first request (its startup) is the run's:
//!   it is read when the first request is about to be sent, once the process
//!   waits for it.
//! - What it ran for a request of an input is the input's, including what it
//!   ran after its reply until it was idle (read at each reply, so a process
//!   replaced between two requests of one input keeps the first's), and what
//!   a process that crashed on the input ran: its counters stay in the file.
//! - What it ran between inputs is the run's (an unbracketed call, a thread).
//! - When the worker retries a request on a fresh process, what the first
//!   process ran of it is the run's, as the worker does not blame the input.
//! - A process whose profile cannot be read makes every input it served
//!   missing, with the reason; a binary whose profiles are all refused (an
//!   unknown raw profile version, say) makes every input missing.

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
    counters,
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

/// How long the source waits for a process to be idle after a reply, and for
/// a fresh process's profile once [`MAX_UNIDLE`] in a row wrote none. A fresh
/// process is otherwise waited for (to write its profile, then to be idle) as
/// long as the worker waits for its first reply: its startup timeout, within
/// [`MIN_STARTUP`] and [`MAX_STARTUP`] or [`MAX_STARTUP_IDLE`].
const IDLE_WAIT: Duration = Duration::from_secs(1);
/// The least a fresh process is waited for, whatever the startup timeout.
const MIN_STARTUP: Duration = Duration::from_secs(2);
/// The most a fresh process is waited for to write its profile (its runtime
/// writes it before `main`).
const MAX_STARTUP: Duration = Duration::from_secs(60);
/// The most a fresh process is waited for to be idle after its startup.
const MAX_STARTUP_IDLE: Duration = Duration::from_secs(600);
/// After how many processes in a row that were not idle in time, no process
/// is waited for to be idle; after how many in a row that wrote no profile in
/// time, a fresh process not running the binary itself is waited for
/// [`IDLE_WAIT`] only.
const MAX_UNIDLE: u32 = 2;
/// After how many processes in a row that wrote no profile in time, a fresh
/// process running the binary itself is waited for [`IDLE_WAIT`] only too.
const MAX_UNPROFILED: u32 = 2 * MAX_UNIDLE;
/// The most notes kept for a run.
const MAX_NOTES: usize = 16;

type Reader = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// A coverage source over the continuous-mode profile files of a worker's
/// processes. See the [module documentation](self).
pub(crate) struct LlvmChild {
    binary: PathBuf,
    dir: PathBuf,
    /// How long a fresh process is waited for.
    startup: Duration,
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
    /// It was sent a request of the current input.
    this_case: bool,
    /// It is gone: it is not waited for to be idle.
    gone: bool,
    /// It was not idle in time once: it is not waited for again.
    unwatched: bool,
    /// When it started, from `/proc/<pid>/stat`: a process with its pid and
    /// another start is another process.
    start_time: Option<u64>,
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
            this_case: false,
            gone: false,
            unwatched: false,
            start_time: None,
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
    /// What the model could not take from the binary; kept across runs.
    model_notes: Vec<String>,
    /// The counters read: the run's window, else the whole section once known.
    range: Range<usize>,
    process: Option<Proc>,
    /// Growth during requests not yet handed out, by counter: the input's.
    pending: BTreeMap<usize, u64>,
    /// Growth outside requests (a process's startup) not yet handed out: the
    /// run's.
    outside: BTreeMap<usize, u64>,
    /// An input is between `begin_case` and `end_case`.
    in_case: bool,
    /// Why the current input's coverage is missing.
    missing: Option<String>,
    /// Why no process is waited for to be idle any more.
    unwatched: Option<String>,
    /// Processes that were not idle in time.
    unidle: u32,
    /// Processes waited for in a row that wrote no profile.
    unprofiled: u32,
    /// Why fresh processes are waited for briefly only, once
    /// [`MAX_UNIDLE`] in a row wrote no profile.
    unprofiled_note: Option<String>,
    notes: Vec<String>,
}

impl State {
    /// Note `why` for the run's report, once, up to [`MAX_NOTES`].
    fn note(&mut self, why: String) {
        if self.notes.contains(&why) {
            return;
        }
        if self.notes.len() < MAX_NOTES {
            self.notes.push(why);
        } else if self.notes.len() == MAX_NOTES {
            self.notes.push("further notes of the llvm child source are left out".to_string());
        }
    }
}

impl LlvmChild {
    /// A source for workers running `binary`, with a fresh profile directory
    /// of its own (mode 0700) under the system's temporary directory; a fresh
    /// worker process is waited for as long as `startup` (at least
    /// [`MIN_STARTUP`]; at most [`MAX_STARTUP`] for its profile and
    /// [`MAX_STARTUP_IDLE`] to be idle), while it runs and is not waiting for
    /// a request.
    pub(crate) fn new(binary: PathBuf, startup: Duration) -> io::Result<LlvmChild> {
        // Absolute, as the worker may run in another directory.
        let dir = fresh_dir(&std::path::absolute(std::env::temp_dir())?)?;
        let startup = startup.clamp(MIN_STARTUP, MAX_STARTUP_IDLE);
        let state = State {
            model: Arc::new(Model::new(Vec::new(), Some(SourceMap::default()))),
            layout: None,
            refused: None,
            model_notes: Vec::new(),
            range: 0..0,
            process: None,
            pending: BTreeMap::new(),
            outside: BTreeMap::new(),
            in_case: false,
            missing: None,
            unwatched: None,
            unidle: 0,
            unprofiled: 0,
            unprofiled_note: None,
            notes: Vec::new(),
        };
        Ok(LlvmChild { binary, dir, startup, state: Mutex::new(state), reader: Mutex::new(None) })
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
    /// take its pid, and so its file name), and so is any other profile in
    /// the directory, a grandchild's.
    pub(crate) fn starting(&self) {
        let mut state = self.lock();
        self.retire(&mut state);
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// A worker process started, with this pid.
    pub(crate) fn started(&self, pid: u32) {
        self.lock().process = Some(Proc::new(pid));
    }

    /// A request is about to be sent to the current worker process.
    pub(crate) fn sending(&self) {
        let mut state = self.lock();
        // A fresh process's startup is the run's: read it once the process
        // waits for its first request.
        if state.process.as_ref().is_some_and(|p| !p.requested) {
            self.read(&mut state, true, true);
        }
        let in_case = state.in_case;
        let Some(p) = state.process.as_mut() else {
            return;
        };
        p.requested = true;
        p.in_flight = true;
        p.this_case |= in_case;
        if in_case && let Some(lost) = p.lost.clone() {
            state.missing.get_or_insert(lost);
        }
    }

    /// The current worker process answered the request it was sent: what it
    /// ran for it, until it is idle, is read now, the input's (the run's for a
    /// request outside an input).
    pub(crate) fn replied(&self) {
        let mut state = self.lock();
        let Some(p) = state.process.as_mut() else {
            return;
        };
        p.in_flight = false;
        let outside = !state.in_case;
        self.read(&mut state, false, outside);
    }

    /// The request in flight is about to be retried on a fresh process: what
    /// the current one ran of it is the run's, as the worker does not blame
    /// the input for its failure (what it ran for earlier requests was read
    /// at their replies).
    pub(crate) fn retrying(&self) {
        if let Some(p) = self.lock().process.as_mut() {
            p.in_flight = false;
            p.this_case = false;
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

    /// The most a fresh process is waited for to write its profile.
    fn profile_wait(&self) -> Duration {
        self.startup.min(MAX_STARTUP)
    }

    fn path_of(&self, pid: u32) -> PathBuf {
        self.dir.join(format!("w-{pid}.profraw"))
    }

    /// Read the current process a last time, delete its profile and forget it.
    /// What it ran since it was last read is the input's if it died with a
    /// request in flight, else the run's (it ran after it was last read idle:
    /// an exit, a thread).
    fn retire(&self, state: &mut State) {
        let Some(p) = state.process.as_mut() else {
            return;
        };
        p.gone = true;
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
        let (pid, mut start_time) = (p.pid, p.start_time);
        let path = self.path_of(pid);
        // `None` when not waiting.
        let deadline = wait.then(|| Instant::now() + self.profile_wait());
        // Once processes in a row wrote no profile, a later one is waited for
        // briefly only, unless it runs the binary itself (its runtime writes the
        // profile before `main`) and fewer than MAX_UNPROFILED did.
        let brief = (state.unprofiled >= MAX_UNIDLE).then(|| Instant::now() + IDLE_WAIT);
        let binary = file_id(&self.binary).filter(|_| state.unprofiled < MAX_UNPROFILED);
        let runs_binary =
            || binary.is_some() && file_id(Path::new(&format!("/proc/{pid}/exe"))) == binary;
        // A process seen waiting for its first request with no profile yet
        // is looked at once more, then writes none.
        let mut seen_waiting = false;
        let read = loop {
            match read_profile(&path) {
                Ok(read) => break Ok(read),
                Err(Unread::Incomplete(why)) if deadline.is_some() => {
                    let activity = activity(pid, &mut start_time);
                    let now = Instant::now();
                    match activity {
                        // It may have finished its profile before it exited.
                        Activity::Gone => {
                            break read_profile(&path).map_err(|unread| {
                                match unread {
                                    Unread::Incomplete(_) => {
                                        Unread::Incomplete(format!("{why} (the process exited)"))
                                    },
                                    refused => refused,
                                }
                            });
                        },
                        _ if deadline.is_some_and(|d| now >= d)
                            || brief.is_some_and(|b| now >= b && !runs_binary()) =>
                        {
                            break Err(Unread::Incomplete(why));
                        },
                        Activity::Waiting if seen_waiting => {
                            break Err(Unread::Incomplete(format!(
                                "{why} (the process waits for its first request without one)"
                            )));
                        },
                        // A wrapper may poll before it execs: look again a
                        // little later.
                        Activity::Waiting => {
                            seen_waiting = true;
                            std::thread::sleep(Duration::from_millis(20));
                        },
                        Activity::Busy | Activity::Unknown(_) => {
                            std::thread::sleep(Duration::from_millis(1));
                        },
                    }
                },
                Err(unread) => break Err(unread),
            }
        };
        if let Some(p) = state.process.as_mut() {
            p.start_time = start_time;
        }
        match &read {
            Err(Unread::Incomplete(_)) if wait => {
                state.unprofiled += 1;
                if state.unprofiled == MAX_UNIDLE {
                    state.unprofiled_note = Some(format!(
                        "{MAX_UNIDLE} worker processes in a row wrote no profile while they \
                         were waited for: later ones not running the binary itself are \
                         waited for {} ms only",
                        IDLE_WAIT.as_millis()
                    ));
                } else if state.unprofiled == MAX_UNPROFILED {
                    state.unprofiled_note = Some(format!(
                        "{MAX_UNPROFILED} worker processes in a row wrote no profile while \
                         they were waited for: later ones are waited for {} ms only",
                        IDLE_WAIT.as_millis()
                    ));
                }
            },
            Ok(_) => {
                state.unprofiled = 0;
                // The run's report still says earlier processes were waited for
                // briefly.
                if let Some(why) = state.unprofiled_note.take() {
                    state.note(format!("{why} (until worker process {pid} wrote one)"));
                }
            },
            Err(_) => {},
        }
        let (file, header, records) = read?;
        match &state.layout {
            None => {
                let mut notes = Vec::new();
                state.model = Arc::new(self.build_model(&records, &mut notes));
                state.model_notes = notes;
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
                        "the profile of worker process {pid} does not list the functions the \
                         first one did: is it the same binary?"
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
        let by_ref = names::by_ref(all_names);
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
                    .inspect(|m| {
                        if m.skipped > 0 {
                            notes.push(format!(
                                "{} functions of {binary} are left without regions: their \
                                 regions span too many lines",
                                m.skipped
                            ));
                        }
                    })
            },
            _ => {
                notes.push(format!(
                    "{binary} carries no coverage mapping: build it with -C instrument-coverage \
                     (clang: -fprofile-instr-generate -fcoverage-mapping)"
                ));
                None
            },
        };
        // Functions the mapping lists without a record in the profile are
        // the binary's uncalled ones, as in-process.
        let absent = map.as_ref().map(|m| counters::absent(&by_ref, &keys, m)).unwrap_or_default();
        let map = map.map_or_else(
            || SourceMap::new(Vec::new(), Vec::new(), vec![None; keys.len()]),
            |m| m.into_source_map(keys.iter().copied().chain(absent.iter().map(|a| a.key))),
        );
        let absent = absent.into_iter().map(|a| (a.function, a.krate)).collect();
        let model = Model::with_absent(functions, absent, Some(map));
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
    /// since they were last read: to the run's with `outside` or when the
    /// process was sent no request yet, else to what is pending for the
    /// input. `wait` for its profile when it has none yet. A live process
    /// with no request in flight is read once it is idle.
    fn read(&self, state: &mut State, wait: bool, outside: bool) {
        let Some(p) = state.process.as_ref() else {
            return;
        };
        if p.lost.is_some() || state.refused.is_some() {
            return;
        }
        let requested = p.requested;
        let fresh = !requested && p.seen.is_none();
        if let Err(unread) = self.open(state, wait && !requested) {
            let why = match unread {
                // Not written yet, and nothing it ran can be lost so far.
                Unread::Incomplete(_) if !requested && !wait => return,
                Unread::Incomplete(why) => why,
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
        self.await_idle(state, if fresh { self.startup } else { IDLE_WAIT });
        let now = match self.counters(state, &range) {
            Ok(now) => now,
            Err(why) => {
                self.lose(state, why);
                return;
            },
        };
        let p = state.process.as_mut().expect("checked above");
        let base = p.seen.take().unwrap_or_else(|| vec![0; range.len()]);
        let to = if requested && !outside { &mut state.pending } else { &mut state.outside };
        for (k, (now, base)) in now.iter().zip(&base).enumerate() {
            if now > base {
                let slot = to.entry(range.start + k).or_insert(0);
                *slot = slot.saturating_add(now - base);
            }
        }
        state.process.as_mut().expect("checked above").seen = Some(now);
    }

    /// Wait, for at most `limit`, until the current process is idle: blocked
    /// reading its next request. Not for a process that is gone, has a
    /// request in flight or was not idle in time once, nor once no process is
    /// waited for.
    fn await_idle(&self, state: &mut State, limit: Duration) {
        let Some(p) = state.process.as_mut() else {
            return;
        };
        if p.gone || p.in_flight || p.unwatched || state.unwatched.is_some() {
            return;
        }
        let pid = p.pid;
        let deadline = Instant::now().checked_add(limit);
        let mut pause = Duration::from_micros(20);
        loop {
            match activity(pid, &mut p.start_time) {
                Activity::Waiting | Activity::Gone => return,
                Activity::Busy if deadline.is_none_or(|d| Instant::now() < d) => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(1));
                },
                Activity::Busy => break,
                Activity::Unknown(why) => {
                    let why = format!(
                        "whether worker process {pid} is idle cannot be seen ({why}): worker \
                         processes are read without waiting for them to be idle, so what one \
                         runs after a reply may be the run's instead of the input's, and the end \
                         of a fresh one's startup its first input's"
                    );
                    state.unwatched = Some(why.clone());
                    state.note(why);
                    return;
                },
            }
        }
        p.unwatched = true;
        state.unidle += 1;
        let mut why = format!(
            "worker process {pid} was not idle (blocked reading its next request) within {} \
             ms; it is read without waiting from now on, so what it runs after a reply may be \
             the run's instead of the input's",
            limit.as_millis()
        );
        if state.unidle >= MAX_UNIDLE {
            why.push_str(&format!(
                ", and so is every later process, as {MAX_UNIDLE} were not idle in time (the end \
             of a fresh one's startup may then be its first input's)"
            ));
            state.unwatched = Some(why.clone());
        }
        state.note(why);
    }

    /// The current process's counters over `range`.
    fn counters(&self, state: &State, range: &Range<usize>) -> Result<Vec<u64>, String> {
        let p = state.process.as_ref().expect("a process");
        let (Some(file), Some(header)) = (&p.file, &p.header) else {
            return Err("its profile is not open".to_string());
        };
        let mut bytes = vec![0u8; range.len() * 8];
        file.read_exact_at(&mut bytes, header.counter_offset(range.start))
            .map_err(|e| format!("its profile could not be read: {e}"))?;
        Ok(bytes.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect())
    }

    /// The current process's profile can no longer be read: the input it is
    /// serving, if it was sent one, is missing, and so is any later one it
    /// is sent.
    fn lose(&self, state: &mut State, why: String) {
        let p = state.process.as_mut().expect("a process");
        let why = format!("worker process {}: {why}", p.pid);
        p.lost = Some(why.clone());
        if p.in_flight || p.this_case {
            state.missing.get_or_insert(why.clone());
        }
        state.note(why);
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

/// What a process is doing, as far as reading its counters goes.
enum Activity {
    /// Blocked reading its standard input, or polling, or writing a pipe that
    /// only the worker drains: it runs nothing until the worker acts.
    Waiting,
    /// Running, or blocked in something else.
    Busy,
    /// Exited, or its pid is another process's now.
    Gone,
    /// It cannot be seen, and why.
    Unknown(String),
}

/// Whether the system call in `/proc/<pid>/syscall` is one a process waits
/// for the worker in: a read of its standard input (descriptor 0), a poll
/// of anything, or a write to its standard output or error (which blocks
/// only on a full pipe).
fn waiting(call: &str) -> bool {
    let mut words = call.split_whitespace();
    let Some(Ok(number)) = words.next().map(str::parse::<libc::c_long>) else {
        return false;
    };
    let first = words.next().and_then(|a| u64::from_str_radix(a.trim_start_matches("0x"), 16).ok());
    let reads =
        [libc::SYS_read, libc::SYS_readv, libc::SYS_pread64, libc::SYS_preadv, libc::SYS_recvfrom];
    let writes = [libc::SYS_write, libc::SYS_writev];
    #[cfg(target_arch = "x86_64")]
    let polls: &[libc::c_long] = &[
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_epoll_pwait,
        libc::SYS_epoll_pwait2,
        libc::SYS_poll,
        libc::SYS_select,
        libc::SYS_epoll_wait,
    ];
    #[cfg(not(target_arch = "x86_64"))]
    let polls: &[libc::c_long] =
        &[libc::SYS_ppoll, libc::SYS_pselect6, libc::SYS_epoll_pwait, libc::SYS_epoll_pwait2];
    (reads.contains(&number) && first == Some(0))
        || (writes.contains(&number) && matches!(first, Some(1 | 2)))
        || polls.contains(&number)
}

/// What process `pid` is doing, from `/proc/<pid>/stat` and
/// `/proc/<pid>/syscall`. `start_time` is when the process was first seen
/// to start: a process with another start time holds a reused pid.
fn activity(pid: u32, start_time: &mut Option<u64>) -> Activity {
    if !alive(pid, start_time) {
        return Activity::Gone;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/syscall")) {
        Ok(call) if waiting(&call) => Activity::Waiting,
        Ok(_) => Activity::Busy,
        // A process that exited since: its system call cannot be read.
        Err(_) if !alive(pid, start_time) => Activity::Gone,
        Err(e) => Activity::Unknown(format!("/proc/{pid}/syscall: {e}")),
    }
}

/// Whether process `pid` runs, and is the one first seen to start at
/// `start_time` (recorded on the first look): not a zombie, not gone, not
/// another process with its pid.
fn alive(pid: u32, start_time: &mut Option<u64>) -> bool {
    // The command name, in parentheses, need not be UTF-8 and may hold
    // anything: the fields follow its last `)`. The state is the 3rd, the
    // start time the 22nd.
    let Some((state, started)) =
        std::fs::read(format!("/proc/{pid}/stat")).ok().as_deref().and_then(parse_stat)
    else {
        return false;
    };
    if matches!(state, b'Z' | b'X') {
        return false;
    }
    match (*start_time, started) {
        (Some(known), Some(now)) => known == now,
        (None, now) => {
            *start_time = now;
            true
        },
        (Some(_), None) => true,
    }
}

/// The device and inode of the file at `path`, following links.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// The state and the start time in the bytes of a `/proc/<pid>/stat`.
fn parse_stat(stat: &[u8]) -> Option<(u8, Option<u64>)> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = stat[close + 1..].split(u8::is_ascii_whitespace).filter(|f| !f.is_empty());
    let state = *fields.next()?.first()?;
    let started = fields.nth(18).and_then(|t| std::str::from_utf8(t).ok()?.parse().ok());
    Some((state, started))
}

/// The profile at `path`, when it is complete: opened without following a
/// link and without blocking, a regular file, its header and records read
/// and checked. A link or another kind of file is refused; a file that is
/// missing, short or cannot be opened now is incomplete.
fn read_profile(path: &Path) -> Result<(File, Header, Vec<Record>), Unread> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(Unread::Incomplete(format!(
                "{} does not exist: was the worker built with continuous-mode coverage (see \
                 `WorkerSpec::llvm_coverage`)?",
                path.display()
            )));
        },
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Unread::Refused(format!("{}: {e}", path.display())));
        },
        Err(e) => return Err(Unread::Incomplete(format!("{}: {e}", path.display()))),
    };
    let meta =
        file.metadata().map_err(|e| Unread::Incomplete(format!("{}: {e}", path.display())))?;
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
            self.read(&mut state, true, true);
        }
        Arc::clone(&state.model)
    }

    fn start_run(&self) {
        let mut state = self.lock();
        state.pending.clear();
        state.outside.clear();
        state.in_case = false;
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
        let open = state.process.as_ref().is_some_and(|p| p.file.is_some() && p.lost.is_none());
        let now = if open { self.counters(&state, &window).ok() } else { None };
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
        state.in_case = true;
        state.missing = state.refused.clone();
        if let Some(p) = state.process.as_mut() {
            p.this_case = false;
        }
        Delta::new(outside)
    }

    fn end_case(&self) -> CaseCoverage {
        let mut state = self.lock();
        self.read(&mut state, false, false);
        state.in_case = false;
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
        // Not waiting for processes to be idle is said in every run.
        let unwatched = state
            .unwatched
            .iter()
            .chain(&state.unprofiled_note)
            .filter(|why| !state.notes.contains(why));
        state
            .refused
            .iter()
            .chain(&state.model_notes)
            .chain(unwatched)
            .chain(&state.notes)
            .cloned()
            .collect()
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
        let report =
            crate::check(&config, crate::gens::string_len(chars, 0..=8), move |s: String| {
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

    /// A function the child's binary maps but never runs, so its profile has no
    /// record of it, is reported never reached, as in-process (upstream's
    /// uncalled functions); the model gains it when it is first built.
    #[test]
    fn a_childs_uncalled_functions_are_never_reached() {
        let Some(child) = child() else {
            return;
        };
        let spec = WorkerSpec::new(child).llvm_coverage(child).state_dir(None);
        let mut worker = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
        let mut config = crate::Config::default()
            .seed(5)
            .tests(20)
            .no_regressions()
            .name("llvm_child_uncalled")
            .coverage_source(worker.coverage_source());
        config.coverage.targets_file = None;
        config.coverage.filter = "child".to_string();
        let chars = crate::gens::pick_from("1@.com".chars().collect());
        let report =
            crate::check(&config, crate::gens::string_len(chars, 0..=4), move |s: String| {
                let _: String = worker.call(&s).unwrap_or_else(|f| f.fail());
            });
        let text = report.to_string();
        assert_eq!(report.status, crate::Status::Passed, "{text}");
        let coverage = report.coverage.as_ref().expect("coverage");
        assert!(coverage.unreached.iter().any(|f| f == "child::never_called"), "{text}");
        assert!(coverage.functions_reached < coverage.functions_total, "{text}");
        assert!(!text.contains("changed other than by growing"), "{text}");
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

    /// Whether `delta` ran any counter of the function whose name ends with `name`.
    fn ran(model: &Model, delta: &Delta, name: &str) -> bool {
        let f = model.functions().iter().find(|f| f.name.ends_with(name)).unwrap();
        let mut values = Vec::new();
        delta.fill(&f.counters, &mut values) && values.iter().any(|&n| n > 0)
    }

    /// What the child runs after its reply, before it reads the next request, is the
    /// input's, however long it takes: the counters are read once it is idle.
    #[test]
    fn what_runs_after_a_reply_is_the_inputs() {
        let Some(child) = child() else {
            return;
        };
        let (mut worker, source) = spawn(child, Restart::AfterWorkerFailure);
        let model = source.model();
        let deltas = cases(&mut worker, &*source, &["after", "zzz"]);
        assert!(ran(&model, &deltas[0], "after_reply"), "the input's: {:?}", source.health());
        assert!(!ran(&model, &deltas[1], "after_reply"));
        assert!(!ran(&model, &source.begin_case(), "after_reply"));
        source.end_case();
        assert!(source.health().is_empty(), "{:?}", source.health());
    }

    /// A request the worker retries on a fresh process, as the first one failed with
    /// it in flight after answering others, is counted once: what the first process
    /// ran of it is the run's.
    #[test]
    fn a_retried_request_is_counted_once() {
        let Some(child) = child() else {
            return;
        };
        let (mut worker, source) = spawn(child, Restart::AfterWorkerFailure);
        let alone = cases(&mut worker, &*source, &["zzz"]).remove(0);
        cases(&mut worker, &*source, &["arm"]);
        let retried = cases(&mut worker, &*source, &["zzz"]).remove(0);
        assert_eq!(worker.stats().spawns, 2, "the request was retried on a fresh process");
        assert_eq!(retried, alone);
    }

    /// An input of two requests, with a fresh process for each, has the coverage of
    /// both: the first process's is read at its reply, before it is replaced.
    #[test]
    fn an_input_keeps_every_request_when_processes_are_replaced() {
        let Some(child) = child() else {
            return;
        };
        let (mut warm, source) = spawn(child, Restart::AfterWorkerFailure);
        let model = source.model();
        let single = cases(&mut warm, &*source, &["12", "zzz"]);
        let mut expected = lines(&model, &single[0], "classify::classify");
        for (line, n) in lines(&model, &single[1], "classify::classify") {
            *expected.entry(line).or_insert(0) += n;
        }
        let (mut fresh, source) = spawn(child, Restart::EveryCase);
        source.begin_case();
        fresh.call_line(&request("12")).unwrap();
        fresh.call_line(&request("zzz")).unwrap();
        let CaseCoverage::Hits(both) = source.end_case() else { panic!("missing") };
        assert_eq!(fresh.stats().spawns, 2);
        assert_eq!(lines(&model, &both, "classify::classify"), expected);
    }

    /// A worker that takes longer to start than a second or two (a wrapper that
    /// sleeps, then `exec`s the child) is waited for, up to its startup timeout.
    #[test]
    fn a_slow_starting_worker_is_waited_for() {
        let Some(child) = child() else {
            return;
        };
        let spec = WorkerSpec::new("/bin/sh")
            .args(["-c".into(), "sleep 2.5; exec \"$0\"".into(), child.as_os_str().to_owned()])
            .llvm_coverage(child)
            .state_dir(None);
        let mut worker = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
        let source = worker.coverage_source().0;
        source.start_run();
        let delta = cases(&mut worker, &*source, &["zzz"]).remove(0);
        assert!(!delta.is_empty());
        assert!(source.health().is_empty(), "{:?}", source.health());
    }

    /// A process whose profile can no longer be read makes the inputs it serves
    /// missing, and no other: not those a fresh process serves after it.
    #[test]
    fn only_inputs_a_lost_process_serves_are_missing() {
        let Some(child) = child() else {
            return;
        };
        let truncate = |source: &LlvmChild| {
            let pid = source.lock().process.as_ref().unwrap().pid;
            std::fs::OpenOptions::new().write(true).open(source.path_of(pid)).unwrap().set_len(0)
        };
        let (mut fresh, source) = spawn(child, Restart::EveryCase);
        let llvm = fresh.llvm_source().unwrap();
        cases(&mut fresh, &*source, &["zzz"]);
        truncate(&llvm).unwrap();
        let after = cases(&mut fresh, &*source, &["zzz"]);
        assert!(!after[0].is_empty(), "a fresh process served it");
        assert!(source.health().iter().any(|n| n.contains("could not be read")));

        let (mut warm, source) = spawn(child, Restart::AfterWorkerFailure);
        let llvm = warm.llvm_source().unwrap();
        cases(&mut warm, &*source, &["zzz"]);
        truncate(&llvm).unwrap();
        source.begin_case();
        warm.call_line(&request("zzz")).unwrap();
        let CaseCoverage::Missing(why) = source.end_case() else { panic!("not missing") };
        assert!(why.contains("could not be read"), "{why}");
    }

    /// The fields of `/proc/<pid>/stat` follow the command name's last `)`, which
    /// need not be UTF-8.
    #[test]
    fn stat_is_read_whatever_the_command_name() {
        let mut stat = b"42 (w\xd0) (x".to_vec();
        stat.extend_from_slice(b") S 1 42 42 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 123456 0 0");
        assert_eq!(parse_stat(&stat), Some((b'S', Some(123456))));
        assert_eq!(parse_stat(b"42 (w) Z"), Some((b'Z', None)));
        assert_eq!(parse_stat(b"42 (w"), None);
        let mut known = None;
        assert!(alive(std::process::id(), &mut known) && known.is_some());
        let mut other = known.map(|t| t + 1);
        assert!(!alive(std::process::id(), &mut other), "another start time is another process");
    }

    /// A process that will not write a profile is not waited for to the end of the
    /// startup timeout: not one that exited, nor one waiting for its first request.
    #[test]
    fn a_process_without_a_profile_is_not_waited_for() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        for program in ["true", "cat"] {
            let source =
                LlvmChild::new(dir.path().join("no-such-binary"), Duration::from_secs(60)).unwrap();
            assert!(source.dir.is_absolute());
            source.starting();
            let mut process = std::process::Command::new(program)
                .stdin(std::process::Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            source.started(process.id());
            source.start_run();
            std::thread::sleep(Duration::from_millis(100));
            let started = Instant::now();
            source.begin_case();
            source.sending();
            let waited = started.elapsed();
            let CaseCoverage::Missing(why) = source.end_case() else { panic!("not missing") };
            let _ = process.kill();
            let _ = process.wait();
            assert!(waited < Duration::from_secs(5), "{program}: waited {waited:?}");
            let expected = if program == "true" { "exited" } else { "waits for its first request" };
            assert!(why.contains(expected), "{program}: {why}");
        }
    }

    /// Processes that write no profile are waited for, each up to the startup
    /// timeout, until two in a row did not; later ones briefly only, unless they
    /// run the instrumented binary itself and fewer than four in a row wrote
    /// none. No wait is longer than [`MAX_STARTUP`] for a profile, whatever the
    /// startup timeout, and once processes write one again they are waited for
    /// as before.
    #[test]
    fn processes_that_write_no_profile_stop_being_waited_for() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let unbounded = LlvmChild::new(dir.path().join("b"), Duration::MAX).unwrap();
        assert_eq!(unbounded.startup, MAX_STARTUP_IDLE);
        assert_eq!(unbounded.profile_wait(), MAX_STARTUP);
        // Busy, and never a profile. As some other program, the third is waited
        // for briefly; as the binary itself, the third and fourth in full and
        // the fifth briefly.
        let sleep = ["/bin/sleep", "/usr/bin/sleep"].into_iter().find(|p| Path::new(p).exists());
        let mut scenarios = vec![(dir.path().join("b"), 3, 2)];
        scenarios.extend(sleep.map(|sleep| (PathBuf::from(sleep), 5, 4)));
        for (binary, processes, full) in scenarios {
            let source = LlvmChild::new(binary.clone(), Duration::from_secs(2)).unwrap();
            source.start_run();
            let mut waits = Vec::new();
            for _ in 0..processes {
                source.starting();
                let mut process = std::process::Command::new(sleep.unwrap_or("sleep"))
                    .arg("30")
                    .stdin(std::process::Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .unwrap();
                source.started(process.id());
                let started = Instant::now();
                source.begin_case();
                source.sending();
                waits.push(started.elapsed());
                assert!(matches!(source.end_case(), CaseCoverage::Missing(_)));
                let _ = process.kill();
                let _ = process.wait();
            }
            let at_full = |w: &Duration| *w >= Duration::from_secs(2);
            let brief = |w: &Duration| *w < Duration::from_millis(1800);
            assert!(waits[..full].iter().all(at_full), "{binary:?}: {waits:?}");
            assert!(waits[full..].iter().all(brief), "{binary:?}: {waits:?}");
            assert!(source.health().iter().any(|n| n.contains("wrote no profile")));
        }
        // A process that writes its profile is still read after them, and the count
        // starts again.
        let Some(child) = child() else {
            return;
        };
        let source = LlvmChild::new(child.clone(), Duration::from_secs(2)).unwrap();
        source.start_run();
        for program in ["sleep", "sleep", "child"] {
            let mut command = if program == "child" {
                std::process::Command::new(child)
            } else {
                let mut sleep = std::process::Command::new("sleep");
                sleep.arg("30");
                sleep
            };
            source.starting();
            let mut process = command
                .env("LLVM_PROFILE_FILE", source.profile_pattern())
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            source.started(process.id());
            source.begin_case();
            source.sending();
            source.replied();
            let coverage = source.end_case();
            let _ = process.kill();
            let _ = process.wait();
            assert_eq!(matches!(coverage, CaseCoverage::Hits(_)), program == "child", "{program}");
        }
        assert!(!source.model().functions().is_empty());
        assert_eq!(source.lock().unprofiled, 0);
        // The run still says earlier processes were waited for briefly; the
        // next one does not.
        assert!(
            source.health().iter().any(|n| n.contains("wrote no profile") && n.contains("until"))
        );
        source.start_run();
        assert!(!source.health().iter().any(|n| n.contains("wrote no profile")));
    }

    /// A worker with no startup limit, or a zero one, is read as any other.
    #[test]
    fn startup_timeouts_of_zero_and_without_end_are_read() {
        let Some(child) = child() else {
            return;
        };
        for startup in [Duration::ZERO, Duration::MAX] {
            let spec = WorkerSpec::new(child)
                .llvm_coverage(child)
                .state_dir(None)
                .startup_timeout(startup)
                .restart(Restart::EveryCase);
            let mut worker = Worker::spawn(spec).unwrap_or_else(|f| panic!("{f}"));
            let source = worker.coverage_source().0;
            source.start_run();
            let deltas = cases(&mut worker, &*source, &["zzz", "12"]);
            assert!(deltas.iter().all(|d| !d.is_empty()), "{startup:?}");
            assert!(source.health().is_empty(), "{startup:?}: {:?}", source.health());
        }
    }

    /// A profile of a version not in the table is refused, with a note, and every
    /// input's coverage is missing; a binary that does not write a profile is lost
    /// the same way.
    #[test]
    fn a_profile_that_cannot_be_read_makes_inputs_missing() {
        let dir = tempfile::tempdir().unwrap();
        let source =
            LlvmChild::new(dir.path().join("no-such-binary"), Duration::from_secs(2)).unwrap();
        let mut bytes = vec![0u8; 19 * 8];
        bytes[..8].copy_from_slice(&0xff6c_7072_6f66_7281u64.to_le_bytes());
        bytes[8] = 12;
        source.starting();
        std::fs::write(source.path_of(1), &bytes).unwrap();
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
        let other =
            LlvmChild::new(dir.path().join("no-such-binary"), Duration::from_secs(2)).unwrap();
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
