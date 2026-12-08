// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The generic wire coverage source: a worker reports, in the reserved `ephyra` key
//! of each reply, the lines the request ran, and [`WireCoverage`] turns that into a
//! [`CoverageSource`].
//!
//! # The format
//!
//! ```text
//! {"id": 7, "output": ..., "ephyra": {
//!   "cov": {
//!     "source": {"name": "python (lines)", "counts": false, "novelty": false},
//!     "files": ["/src/app/parse.py"],
//!     "t": [[0, "app::parse::parse", [3, 4, 5, 9]]],
//!     "h": [[0, 1], [1, 1], [3, 1]]
//!   },
//!   "at": {"file": "/src/app/parse.py", "line": 9}
//! }}
//! ```
//!
//! Every part is optional, in any reply.
//!
//! - `source` names the source in the report, with its granularity, and says whether
//!   its counts mean anything (`counts`; without them every count reads 1) and
//!   whether it reports a line only the first time a run reaches it (`novelty`).
//! - `files` adds file names; the first one a worker process sends is its file 0,
//!   the next file 1, and so on.
//! - `t` adds functions to the table: `[file, name, lines]`. Each line is a counter;
//!   the worker's first counter is 0, and the counters of each function follow those
//!   of the one before. Names are `::`-separated paths (`module::Class::method`), as
//!   the coverage filter and the grid read them. A function has at least one line.
//! - `h` gives the counters this request hit, `[counter, count]`, in the worker's
//!   numbering, which must be in the table by then (this reply or an earlier one).
//! - `at` is where the request failed (the innermost frame in the code under test of
//!   an exception, say), for fault localization.
//!
//! The numbering is per worker process: a fresh worker starts again at file 0 and
//! counter 0. A function it sends again (the same file, name and lines) keeps the
//! counters it had, so coverage from before and after a restart adds up.
//!
//! # What is checked
//!
//! The worker is not trusted. Its file and function names are shown escaped (control,
//! bidirectional and invisible format characters), and are limited to 4096 and 1024
//! bytes.
//! A counter outside its table, a count that is not a whole number, or a malformed
//! hit makes that input's coverage missing; a malformed table addition makes the
//! coverage of every later input of that worker process missing, since its numbering
//! can no longer be followed. Counts saturate; without `counts`, a counter is hit at
//! most once per input. The table stops growing at [`WireLimits`] (by default a
//! million counters and 100 000 files) or at 64 MiB of function names (fixed), with
//! a warning; hits on what it refused are dropped. One worker process may number at
//! most twice those limits (what the table refused and what it sent twice count
//! too), and no function may span more than 65 536 lines or name a line twice (a
//! worker merges statements that share a line): past that its numbering is lost.
//! File contents reach the grid only through a reader the worker installs (see
//! `WorkerSpec::source_roots`).

use std::{
    collections::{
        BTreeMap,
        HashMap,
    },
    ops::Range,
    sync::{
        Arc,
        Mutex,
        MutexGuard,
    },
};

use serde_json::Value;

use super::{
    model::{
        Delta,
        LineTable,
        Model,
    },
    source::{
        CaseCoverage,
        CoverageSource,
        SourceInfo,
    },
};

/// The longest file name a worker may send, in bytes.
const MAX_PATH: usize = 4096;
/// The longest function name a worker may send, in bytes.
const MAX_NAME: usize = 1024;
/// The longest source name a worker may send, in bytes.
const MAX_SOURCE_NAME: usize = 64;
/// The most bytes of function names the table holds.
const MAX_NAME_BYTES: usize = 64 << 20;
/// The most notes a run's health takes from [`WireCoverage::note_once`].
const MAX_NOTES: usize = 32;
/// The most lines one function may span, first to last: the grid shows each.
const MAX_SPAN: u32 = 1 << 16;

/// How large a [`WireCoverage`] table may grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WireLimits {
    /// Counters (lines) in the table. Default 1 000 000.
    pub counters: usize,
    /// Distinct files in the table. Default 100 000.
    pub files: usize,
}

impl Default for WireLimits {
    fn default() -> Self {
        WireLimits { counters: 1_000_000, files: 100_000 }
    }
}

impl WireLimits {
    /// Limits of `counters` counters and `files` files.
    pub fn new(counters: usize, files: usize) -> Self {
        WireLimits { counters, files }
    }
}

type Reader = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// (file id, name, lines) to the table's counters for that function.
type Interned = HashMap<(usize, String, Vec<u32>), Range<usize>>;

/// A coverage source fed with the `ephyra` key of a worker's replies (the format is in
/// the [module documentation](self)). `ephyra::worker` feeds one for every worker;
/// anything else that speaks the format can feed one with [`reply`](Self::reply),
/// [`failed`](Self::failed) and [`process_started`](Self::process_started).
pub struct WireCoverage {
    state: Mutex<State>,
    reader: Mutex<Option<Reader>>,
}

impl std::fmt::Debug for WireCoverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock();
        f.debug_struct("WireCoverage")
            .field("info", &state.info)
            .field("counters", &state.table.counters())
            .finish_non_exhaustive()
    }
}

impl Default for WireCoverage {
    fn default() -> Self {
        WireCoverage::new()
    }
}

/// What the current worker process sent: its numbering.
#[derive(Default)]
struct Process {
    /// Its file ids, to the source's (an index in `State::file_names`), or `None`
    /// when the table refused the file.
    files: Vec<Option<usize>>,
    /// Its counters, to the table's, or `None` when the table refused them.
    counters: Vec<Option<usize>>,
    /// Why its numbering can no longer be followed.
    lost: Option<String>,
    /// Replies it gave.
    replies: u64,
}

struct State {
    limits: WireLimits,
    table: LineTable,
    /// The functions of the table, to their counters.
    interned: Interned,
    /// The files the table took (it may not have functions of them yet), to their
    /// ids, and their names (escaped) by id.
    files: HashMap<String, usize>,
    file_names: Vec<String>,
    /// Bytes of the function names in the table.
    name_bytes: usize,
    process: Process,
    info: SourceInfo,
    /// Hits since the last input began or ended, by table counter.
    pending: BTreeMap<usize, u64>,
    /// Why the current input's coverage is missing.
    missing: Option<String>,
    /// Where the current input failed.
    at: Option<(String, u32)>,
    /// Where the input that ended last failed.
    last_at: Option<(String, u32)>,
    /// Problems since the run started, for the report.
    notes: Vec<String>,
    /// Problems that hold for every run (what a translated table left out).
    standing: Vec<String>,
    /// The keys of the notes [`WireCoverage::note_once`] took this run.
    noted: std::collections::HashSet<u64>,
    /// The table refused something during this run, and that was noted.
    full_noted: bool,
    /// The next request should go to a fresh worker process.
    recycle: bool,
}

impl WireCoverage {
    /// An empty source with the default [`WireLimits`].
    pub fn new() -> Self {
        WireCoverage::with_limits(WireLimits::default())
    }

    /// An empty source whose table grows to at most `limits`.
    pub fn with_limits(limits: WireLimits) -> Self {
        let state = State {
            limits,
            table: LineTable::new(),
            interned: HashMap::new(),
            files: HashMap::new(),
            file_names: Vec::new(),
            name_bytes: 0,
            process: Process::default(),
            info: SourceInfo::new("wire (lines)"),
            pending: BTreeMap::new(),
            missing: None,
            at: None,
            last_at: None,
            notes: Vec::new(),
            standing: Vec::new(),
            noted: std::collections::HashSet::new(),
            full_noted: false,
            recycle: false,
        };
        WireCoverage { state: Mutex::new(state), reader: Mutex::new(None) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A new worker process started: its files and counters are numbered from 0
    /// again.
    pub fn process_started(&self) {
        self.lock().process = Process::default();
    }

    /// A request was answered; `ephyra` is the reply's `ephyra` key, if it had one.
    pub fn reply(&self, ephyra: Option<&Value>) {
        let mut state = self.lock();
        state.process.replies += 1;
        if let Some(ephyra) = ephyra {
            state.apply(ephyra);
        }
    }

    /// A request failed (no reply came, or not one that could be read): the coverage
    /// of the input it belongs to is missing, for `why`.
    pub fn failed(&self, why: &str) {
        let mut state = self.lock();
        state.missing.get_or_insert_with(|| clean(why, MAX_PATH));
    }

    /// Apply table additions (and a source description) that are not a reply: what a
    /// translated source (JaCoCo's) announces to a fresh worker process.
    #[cfg_attr(not(all(feature = "worker", target_os = "linux")), allow(dead_code))]
    pub(crate) fn announce(&self, ephyra: &Value) {
        self.lock().apply(ephyra);
    }

    /// Note a problem for this run's health once per `key` (at most `MAX_NOTES` notes a
    /// run): `note` is made only for a key not seen this run.
    #[cfg_attr(not(all(feature = "worker", target_os = "linux")), allow(dead_code))]
    pub(crate) fn note_once(&self, key: u64, note: impl FnOnce() -> String) {
        let mut state = self.lock();
        if state.notes.len() < MAX_NOTES && state.noted.insert(key) {
            state.notes.push(note());
        }
    }

    /// Problems that hold for every run, in each run's health.
    #[cfg_attr(not(all(feature = "worker", target_os = "linux")), allow(dead_code))]
    pub(crate) fn set_standing_notes(&self, notes: Vec<String>) {
        self.lock().standing = notes;
    }

    /// Install the reader of file contents for the grid.
    #[cfg_attr(not(all(feature = "worker", target_os = "linux")), allow(dead_code))]
    pub(crate) fn set_reader(&self, reader: Reader) {
        *self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reader);
    }

    /// Whether the next request should go to a fresh worker process (once).
    #[cfg_attr(not(all(feature = "worker", target_os = "linux")), allow(dead_code))]
    pub(crate) fn take_recycle(&self) -> bool {
        std::mem::take(&mut self.lock().recycle)
    }
}

impl State {
    fn apply(&mut self, ephyra: &Value) {
        let Some(ephyra) = ephyra.as_object() else {
            self.miss("its `ephyra` key is not an object".to_string());
            return;
        };
        if let Some(at) = ephyra.get("at") {
            self.at = location(at);
        }
        let Some(cov) = ephyra.get("cov") else {
            return;
        };
        let Some(cov) = cov.as_object() else {
            self.miss("its `ephyra.cov` is not an object".to_string());
            return;
        };
        if let Some(source) = cov.get("source") {
            self.describe(source);
        }
        if let Some(lost) = &self.process.lost {
            let why = format!("the worker's coverage numbering was lost earlier: {lost}");
            self.miss(why);
            return;
        }
        if let Err(why) = self.grow(cov.get("files"), cov.get("t")) {
            self.miss(why.clone());
            self.process.lost = Some(why);
            return;
        }
        if let Some(hits) = cov.get("h") {
            match self.hits(hits) {
                Ok(hits) => {
                    let counts = self.info.has_counts;
                    for (counter, count) in hits {
                        let slot = self.pending.entry(counter).or_default();
                        // Without counts, a line two requests of one input ran is
                        // still hit once.
                        *slot = if counts { slot.saturating_add(count) } else { 1 };
                    }
                },
                Err(why) => self.miss(why),
            }
        }
    }

    fn miss(&mut self, why: String) {
        self.missing.get_or_insert(why);
    }

    fn describe(&mut self, source: &Value) {
        let Some(source) = source.as_object() else {
            return;
        };
        if let Some(name) = source.get("name").and_then(Value::as_str) {
            self.info.name = clean(name, MAX_SOURCE_NAME);
        }
        if let Some(counts) = source.get("counts").and_then(Value::as_bool) {
            self.info.has_counts = counts;
        }
        if let Some(novelty) = source.get("novelty").and_then(Value::as_bool) {
            self.info.novelty_only = novelty;
        }
    }

    /// Apply the file and table additions of one reply.
    fn grow(&mut self, files: Option<&Value>, table: Option<&Value>) -> Result<(), String> {
        if let Some(files) = files {
            let files = files.as_array().ok_or("its `files` is not an array")?;
            for file in files {
                let file = file.as_str().ok_or("a file name that is not a string")?;
                if file.len() > MAX_PATH {
                    return Err(format!("a file name longer than {MAX_PATH} bytes"));
                }
                let most = self.limits.files.saturating_mul(2);
                if self.process.files.len() >= most {
                    return Err(format!("more than {most} files from one worker"));
                }
                let file = clean(file, MAX_PATH);
                let id = match self.files.get(&file) {
                    Some(&id) => Some(id),
                    None if self.files.len() < self.limits.files => {
                        let id = self.file_names.len();
                        self.files.insert(file.clone(), id);
                        self.file_names.push(file);
                        Some(id)
                    },
                    None => {
                        self.note_full();
                        None
                    },
                };
                self.process.files.push(id);
            }
        }
        let Some(table) = table else {
            return Ok(());
        };
        let table = table.as_array().ok_or("its `t` is not an array")?;
        for entry in table {
            let (file, name, lines) = entry
                .as_array()
                .filter(|e| e.len() == 3)
                .map(|e| (&e[0], &e[1], &e[2]))
                .ok_or("a table entry that is not [file, name, lines]")?;
            let file = file
                .as_u64()
                .and_then(|f| self.process.files.get(usize::try_from(f).ok()?))
                .copied()
                .ok_or("a table entry naming a file it did not send")?;
            let name = name.as_str().ok_or("a function name that is not a string")?;
            if name.len() > MAX_NAME {
                return Err(format!("a function name longer than {MAX_NAME} bytes"));
            }
            let lines: Vec<u32> = lines
                .as_array()
                .ok_or("a function's lines that are not an array")?
                .iter()
                .map(|l| l.as_u64().and_then(|l| u32::try_from(l).ok()).filter(|&l| l > 0))
                .collect::<Option<_>>()
                .ok_or("a line that is not a number from 1 to 2^32 - 1")?;
            let (Some(&first), Some(&last)) = (lines.iter().min(), lines.iter().max()) else {
                return Err("a function with no lines".to_string());
            };
            if last - first >= MAX_SPAN {
                return Err(format!("a function spanning more than {MAX_SPAN} lines"));
            }
            let mut distinct = lines.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() != lines.len() {
                return Err("a function with a line twice".to_string());
            }
            let most = self.limits.counters.saturating_mul(2);
            if self.process.counters.len().saturating_add(lines.len()) > most {
                return Err(format!("more than {most} counters from one worker"));
            }
            let n = lines.len();
            match file.and_then(|file| self.intern(file, clean(name, MAX_NAME), lines)) {
                Some(counters) => self.process.counters.extend(counters.map(Some)),
                None => self.process.counters.extend(std::iter::repeat_n(None, n)),
            }
        }
        Ok(())
    }

    /// The table's counters for a function, added if it is new and fits.
    fn intern(&mut self, file: usize, name: String, lines: Vec<u32>) -> Option<Range<usize>> {
        let key = (file, name, lines);
        if let Some(found) = self.interned.get(&key) {
            return Some(found.clone());
        }
        let (file, name, lines) = &key;
        if self.table.counters().saturating_add(lines.len()) > self.limits.counters
            || self.name_bytes.saturating_add(name.len()) > MAX_NAME_BYTES
        {
            self.note_full();
            return None;
        }
        self.name_bytes += name.len();
        let counters = self.table.add(&self.file_names[*file], name, lines);
        self.interned.insert(key, counters.clone());
        Some(counters)
    }

    fn note_full(&mut self) {
        if !self.full_noted {
            self.full_noted = true;
            self.notes.push(format!(
                "the coverage table is full ({} counters in {} files and {} bytes of names, \
                 limits {}, {} and {MAX_NAME_BYTES}); code the worker reported after that is \
                 not tracked",
                self.table.counters(),
                self.files.len(),
                self.name_bytes,
                self.limits.counters,
                self.limits.files
            ));
        }
    }

    /// One reply's hits, in the table's numbering; hits on what the table refused are
    /// dropped.
    fn hits(&self, hits: &Value) -> Result<Vec<(usize, u64)>, String> {
        let hits = hits.as_array().ok_or("its `h` is not an array")?;
        let mut out = Vec::with_capacity(hits.len());
        for hit in hits {
            let (counter, count) = hit
                .as_array()
                .filter(|h| h.len() == 2)
                .and_then(|h| Some((h[0].as_u64()?, h[1].as_u64()?)))
                .ok_or("a hit that is not [counter, count] in whole numbers")?;
            let known = self.process.counters.len();
            let slot = usize::try_from(counter)
                .ok()
                .and_then(|c| self.process.counters.get(c))
                .ok_or_else(|| {
                    format!("a hit on counter {counter}, outside its table of {known}")
                })?;
            if let Some(counter) = *slot
                && count > 0
            {
                out.push((counter, if self.info.has_counts { count } else { 1 }));
            }
        }
        Ok(out)
    }
}

/// A failure location `{"file", "line"}`, or `None` when it is not one.
fn location(at: &Value) -> Option<(String, u32)> {
    let file = at.get("file")?.as_str().filter(|f| f.len() <= MAX_PATH)?;
    let line = u32::try_from(at.get("line")?.as_u64()?).ok()?;
    Some((clean(file, MAX_PATH), line))
}

/// `text`, cut to `max` bytes, with control and bidirectional-override characters
/// escaped, so that what a worker names cannot forge or reorder report text.
pub(crate) fn clean(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    for c in text.chars() {
        // Bidirectional marks and overrides, invisible format characters, line and
        // paragraph separators.
        let format = matches!(
            c,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
        );
        let mut buf = [0; 4];
        let escaped;
        let piece: &str = if c.is_control() || format {
            escaped = format!("\\u{{{:x}}}", c as u32);
            &escaped
        } else {
            c.encode_utf8(&mut buf)
        };
        if out.len() + piece.len() > max {
            break;
        }
        out.push_str(piece);
    }
    out
}

impl CoverageSource for WireCoverage {
    fn info(&self) -> SourceInfo {
        self.lock().info.clone()
    }

    fn model(&self) -> Arc<Model> {
        self.lock().table.model()
    }

    fn start_run(&self) {
        let mut state = self.lock();
        state.pending.clear();
        state.missing = None;
        state.at = None;
        state.last_at = None;
        state.notes.clear();
        state.noted.clear();
        state.full_noted = false;
        // A worker that reports each line once only has reported, to an earlier run,
        // lines this run may reach again: it starts afresh.
        state.recycle = state.info.novelty_only && state.process.replies > 0;
    }

    fn begin_case(&self) -> Delta {
        let mut state = self.lock();
        state.missing = None;
        state.at = None;
        Delta::new(std::mem::take(&mut state.pending))
    }

    fn end_case(&self) -> CaseCoverage {
        let mut state = self.lock();
        let hits = Delta::new(std::mem::take(&mut state.pending));
        state.last_at = state.at.take();
        match state.missing.take() {
            Some(why) => CaseCoverage::Missing(why),
            None => CaseCoverage::Hits(hits),
        }
    }

    fn failure_location(&self) -> Option<(String, u32)> {
        self.lock().last_at.clone()
    }

    fn source_text(&self, file: &str) -> Option<String> {
        let reader = self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.as_ref()?(file)
    }

    fn health(&self) -> Vec<String> {
        let state = self.lock();
        state.standing.iter().chain(&state.notes).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn hits(case: CaseCoverage) -> Vec<(usize, u64)> {
        match case {
            CaseCoverage::Hits(delta) => delta.hits().to_vec(),
            CaseCoverage::Missing(why) => panic!("missing: {why}"),
        }
    }

    fn table() -> Value {
        json!({"cov": {"files": ["/a.py"], "t": [[0, "a::f", [1, 2, 3]], [0, "a::g", [5]]]}})
    }

    /// Coverage that arrives between two inputs is the run's: the next `begin_case`
    /// returns it, and the next input's `end_case` does not carry it.
    #[test]
    fn unbracketed_hits_are_the_runs() {
        let wire = WireCoverage::new();
        wire.start_run();
        wire.reply(Some(&table()));
        // An unbracketed call (the flakiness rerun) hits counters 0 and 3.
        wire.reply(Some(&json!({"cov": {"h": [[0, 1], [3, 1]]}})));
        let outside = wire.begin_case();
        assert_eq!(outside.hits(), [(0, 1), (3, 1)]);
        wire.reply(Some(&json!({"cov": {"h": [[1, 1]]}})));
        assert_eq!(hits(wire.end_case()), [(1, 1)]);
        assert!(wire.begin_case().is_empty());
        wire.reply(Some(&json!({"cov": {"h": [[2, 4]]}})));
        assert_eq!(wire.end_run().hits(), [(2, 4)]);
    }

    #[test]
    fn a_failed_request_makes_its_input_missing() {
        let wire = WireCoverage::new();
        wire.reply(Some(&table()));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[0, 1]]}})));
        wire.failed("the worker timed out");
        assert_eq!(wire.end_case(), CaseCoverage::Missing("the worker timed out".into()));
        // A failure between inputs is not the next input's.
        wire.failed("crashed in the rerun");
        wire.begin_case();
        assert_eq!(hits(wire.end_case()), []);
    }

    #[test]
    fn ids_are_checked_and_counts_saturate() {
        let wire = WireCoverage::new();
        wire.reply(Some(&table()));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[4, 1]]}})));
        match wire.end_case() {
            CaseCoverage::Missing(why) => assert!(why.contains("outside its table of 4"), "{why}"),
            other => panic!("{other:?}"),
        }
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[1, u64::MAX], [1, 5]]}})));
        wire.reply(Some(&json!({"cov": {"h": [[1, 7], [2, 0]]}})));
        assert_eq!(hits(wire.end_case()), [(1, u64::MAX)]);
        for bad in [json!([[1, -1]]), json!([[1, 1.5]]), json!([[1]]), json!({"1": 1})] {
            wire.begin_case();
            wire.reply(Some(&json!({"cov": {"h": bad}})));
            assert!(matches!(wire.end_case(), CaseCoverage::Missing(_)), "{bad}");
        }
    }

    #[test]
    fn a_bad_table_loses_the_process_until_a_new_one_starts() {
        let wire = WireCoverage::new();
        wire.reply(Some(&table()));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"t": [[9, "a::h", [1]]]}})));
        assert!(matches!(wire.end_case(), CaseCoverage::Missing(_)));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[0, 1]]}})));
        match wire.end_case() {
            CaseCoverage::Missing(why) => assert!(why.contains("lost earlier"), "{why}"),
            other => panic!("{other:?}"),
        }
        // A fresh worker numbers from 0 again; its functions keep their counters.
        wire.process_started();
        wire.reply(Some(&json!({"cov": {"files": ["/a.py"], "t": [[0, "a::g", [5]]]}})));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[0, 1]]}})));
        assert_eq!(hits(wire.end_case()), [(3, 1)]);
        assert_eq!(wire.model().functions().len(), 2);
    }

    #[test]
    fn the_table_is_capped_and_names_are_escaped() {
        let wire = WireCoverage::with_limits(WireLimits::new(4, 1));
        wire.reply(Some(&json!({"cov": {
            "files": ["/a\u{1b}[2J.py", "/b.py"],
            "t": [[0, "a::f\nline", [1, 2, 3]], [0, "a::g", [5, 6]], [1, "b::h", [1]]],
            "h": [[0, 1], [3, 1], [5, 1]],
        }})));
        let model = wire.model();
        assert_eq!(model.functions().len(), 1, "the second function and the file b do not fit");
        assert_eq!(model.functions()[0].name, "a::f\\u{a}line");
        assert_eq!(wire.begin_case().hits(), [(0, 1)], "hits on refused code are dropped");
        assert_eq!(wire.health().len(), 1, "{:?}", wire.health());
        assert_eq!(clean("a\u{202e}b", 100), "a\\u{202e}b");
        assert_eq!(clean("a\u{2028}\u{feff}", 100), "a\\u{2028}\\u{feff}");
        assert_eq!(clean("abcdef", 3), "abc");
        assert_eq!(clean("ab\n", 4), "ab", "an escape that does not fit is cut whole");
        assert_eq!(clean("aé", 2), "a", "so is a character");
    }

    /// What one worker process numbers is bounded too, whatever it sends again.
    #[test]
    fn a_worker_that_numbers_without_end_is_lost() {
        let wire = WireCoverage::with_limits(WireLimits::new(4, 2));
        wire.reply(Some(&table()));
        for _ in 0..4 {
            wire.reply(Some(&json!({"cov": {"t": [[0, "a::g", [5]]]}})));
        }
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"t": [[0, "a::g", [5]]]}})));
        match wire.end_case() {
            CaseCoverage::Missing(why) => assert!(why.contains("more than 8 counters"), "{why}"),
            other => panic!("{other:?}"),
        }
        let wire = WireCoverage::new();
        wire.begin_case();
        wire.reply(Some(
            &json!({"cov": {"files": ["/a.py"], "t": [[0, "a::f", [1, 4_000_000_000u32]]]}}),
        ));
        match wire.end_case() {
            CaseCoverage::Missing(why) => assert!(why.contains("spanning more than"), "{why}"),
            other => panic!("{other:?}"),
        }
        let wire = WireCoverage::with_limits(WireLimits::new(4, 1));
        wire.reply(Some(&json!({"cov": {"files": ["/a.py", "/a.py"]}})));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"files": ["/a.py"]}})));
        assert!(matches!(wire.end_case(), CaseCoverage::Missing(_)));
    }

    /// Function names fill the table too; a line named twice loses the numbering.
    #[test]
    fn names_are_capped_and_lines_distinct() {
        let wire = WireCoverage::new();
        let name = "n".repeat(MAX_NAME);
        let fit = MAX_NAME_BYTES / MAX_NAME;
        wire.reply(Some(&json!({"cov": {"files": ["/a.py"]}})));
        for chunk in (0..fit + 1).collect::<Vec<_>>().chunks(4096) {
            let t: Vec<_> = chunk.iter().map(|&i| json!([0, name, [i + 1]])).collect();
            wire.reply(Some(&json!({"cov": {"t": t}})));
        }
        assert_eq!(wire.model().functions().len(), fit);
        let health = wire.health();
        assert!(health.len() == 1 && health[0].contains("bytes of names"), "{health:?}");
        let wire = WireCoverage::new();
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"files": ["/a.py"], "t": [[0, "a::f", [3, 4, 4]]]}})));
        match wire.end_case() {
            CaseCoverage::Missing(why) => assert!(why.contains("a line twice"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    /// Without counts, a line two requests of one input ran is hit once.
    #[test]
    fn without_counts_a_line_is_hit_once_per_input() {
        let wire = WireCoverage::new();
        wire.reply(Some(&json!({"cov": {"source": {"counts": false}}})));
        wire.reply(Some(&table()));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[0, 1], [1, 1]]}})));
        wire.reply(Some(&json!({"cov": {"h": [[0, 1]]}})));
        assert_eq!(hits(wire.end_case()), [(0, 1), (1, 1)]);
    }

    #[test]
    fn the_source_describes_itself() {
        let wire = WireCoverage::new();
        assert_eq!(wire.info().name, "wire (lines)");
        wire.reply(Some(&json!({"cov": {"source": {"name": "python (lines)", "counts": false, "novelty": true}}})));
        let info = wire.info();
        assert_eq!(
            (info.name.as_str(), info.has_counts, info.novelty_only),
            ("python (lines)", false, true)
        );
        wire.reply(Some(&table()));
        wire.begin_case();
        wire.reply(Some(&json!({"cov": {"h": [[0, 9]]}, "at": {"file": "/a.py", "line": 2}})));
        assert_eq!(hits(wire.end_case()), [(0, 1)], "no counts: every count is 1");
        assert_eq!(wire.failure_location(), Some(("/a.py".into(), 2)));
        // A worker that reports each line once is replaced when a new run starts.
        wire.start_run();
        assert!(wire.take_recycle() && !wire.take_recycle());
    }
}
