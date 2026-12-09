// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Node workers ([`WorkerSpec::node`](super::WorkerSpec::node)): the relay that runs the
//! module's function, and, with the `coverage-model` feature, V8 block coverage taken
//! around every request over the DevTools protocol, through the same pipes.
//!
//! The relay (`ephyra_worker.js`, run with `node -e`) answers three kinds of line:
//! `{"cdp":n,"method":..,"params":..}` is posted to an in-process `inspector.Session`
//! and answered `{"cdp":n,"result":..}` or `{"cdp":n,"error":".."}`; `{"load":1}`
//! imports the module, after coverage started, and is answered `{"load":true}`; any
//! other line is a request. Nothing listens on a port, and the relay refuses to run
//! where the inspector already does (`--inspect` in `NODE_OPTIONS`).
//!
//! Before its first request a fresh worker gets `Profiler.enable`,
//! `Profiler.startPreciseCoverage` (call counts, block coverage), `Debugger.enable`
//! (for `Debugger.getScriptSource`) with every pause skipped (a `debugger` statement
//! would stop the thread the session runs on), then `load`, then a take
//! (`Profiler.takePreciseCoverage`, which resets the counts) whose functions (the
//! module's) go in the table and whose hits (its body's) are no request's. From then
//! on the relay takes coverage itself, in the same event-loop turn as it calls the
//! function and as the call returns, and answers the driver's take after the reply
//! with both: the first with its counts zeroed (what ran between requests, a timer
//! an earlier request left: its functions join the table, its hits are no
//! request's), then the second (the request's). What runs while an `async` function
//! awaits counts as its request's. Before a later request the driver makes one round
//! trip (`Profiler.enable`) to see that the worker is free. V8's ranges are mapped to
//! lines ([`coverage::v8`](crate::coverage::v8)) and handed on in the generic wire
//! format.
//!
//! What is covered: every script with a `file:` URL outside `node_modules`.
//!
//! The worker is not trusted. Each line it writes is read up to 64 MiB; lone UTF-16
//! surrogates, which JSON can carry and serde cannot, read as U+FFFD; what the driver
//! does before a request, and the take after its reply, each have the call's time
//! limit, for every DevTools call they make together (the relay's own takes count in
//! the request's); what a process may
//! make the driver remember is bounded (scripts, lines, counters). A reply that cannot
//! be followed (a wrong id, not JSON) ends the worker; a DevTools call that fails ends
//! the worker process's coverage, each later input's coverage reading as missing.

use std::time::{
    Duration,
    Instant,
};

use {
    super::{
        FailureKind,
        Live,
        WorkerSpec,
        failure,
    },
    serde::Deserialize,
    serde_json::Value,
};

/// The relay, run with `node -e`.
pub(super) const RELAY: &str = include_str!("ephyra_worker.js");

/// The longest relay line read: the coverage of every script, or a script's source.
const MAX_DEVTOOLS: usize = 64 << 20;

/// A Node worker process's state.
#[derive(Default)]
pub(super) struct Session {
    loaded: bool,
    /// The last DevTools call's id.
    #[cfg(feature = "coverage-model")]
    next: u64,
    #[cfg(feature = "coverage-model")]
    coverage: Option<cover::Tracker>,
    /// Why this process's coverage was given up.
    #[cfg(feature = "coverage-model")]
    lost: Option<String>,
}

/// What went wrong in a DevTools call.
#[cfg(feature = "coverage-model")]
enum Fault {
    /// The worker crashed, timed out or broke the framing.
    Worker(FailureKind),
    /// Its reply cannot be followed (not JSON, a wrong id): what it writes next may be
    /// anything.
    Lost(String),
    /// The call failed, or its result was not what it should be; the next reply is
    /// still the next call's.
    Reply(String),
}

#[cfg(feature = "coverage-model")]
impl Fault {
    /// What the worker did, said after a reply it gave, when it cannot go on; or, for
    /// a call that failed, why the coverage is lost.
    fn after_reply(self, limit: Duration) -> Result<String, String> {
        match self {
            Fault::Worker(FailureKind::TimedOut { .. }) => {
                Ok(format!("did not give its coverage within {}", failure::millis(limit)))
            },
            Fault::Worker(FailureKind::Crashed { exit }) => Ok(exit.to_string()),
            Fault::Worker(kind) => Ok(format!("broke the protocol ({})", kind_detail(kind))),
            Fault::Lost(detail) => Ok(format!("broke the DevTools protocol ({detail})")),
            Fault::Reply(detail) => Err(detail),
        }
    }
}

#[cfg(feature = "coverage-model")]
fn kind_detail(kind: FailureKind) -> String {
    match kind {
        FailureKind::Protocol { detail } => detail,
        FailureKind::Spawn(error) => error.to_string(),
        FailureKind::Crashed { exit } => exit.to_string(),
        FailureKind::TimedOut { after } => format!("timed out after {}", failure::millis(after)),
    }
}

/// A timeout of a step of the work before a request, as the time limit of all of it.
fn whole(kind: FailureKind, limit: Duration) -> FailureKind {
    match kind {
        FailureKind::TimedOut { .. } => FailureKind::TimedOut { after: limit },
        kind => kind,
    }
}

/// `line` with every escaped lone UTF-16 surrogate (`\ud800` alone) replaced by
/// `�`: JavaScript strings may hold them, and `JSON.stringify` writes them so, but
/// serde rejects them. Pairs, and everything else, are kept as they are.
pub(super) fn well_formed(line: Vec<u8>) -> Vec<u8> {
    if !line.windows(2).any(|w| w == b"\\u") {
        return line;
    }
    let unit = |at: usize| -> Option<u16> {
        let hex = line.get(at..at + 6)?;
        if &hex[..2] != b"\\u" || !hex[2..].iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u16::from_str_radix(std::str::from_utf8(&hex[2..]).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        if line[i] != b'\\' {
            out.push(line[i]);
            i += 1;
            continue;
        }
        match unit(i) {
            Some(0xd800..=0xdbff)
                if unit(i + 6).is_some_and(|l| (0xdc00..=0xdfff).contains(&l)) =>
            {
                out.extend_from_slice(&line[i..i + 12]);
                i += 12;
            },
            Some(0xd800..=0xdfff) => {
                out.extend_from_slice(b"\\ufffd");
                i += 6;
            },
            _ => {
                // Any other escape: its backslash and the character after it.
                let end = (i + 2).min(line.len());
                out.extend_from_slice(&line[i..end]);
                i = end;
            },
        }
    }
    out
}

/// One line to the relay, and its reply line, within what is left until `deadline`.
fn exchange(live: &mut Live, line: &Value, deadline: Instant) -> Result<Vec<u8>, FailureKind> {
    let mut request = line.to_string().into_bytes();
    request.push(b'\n');
    let left = deadline.saturating_duration_since(Instant::now());
    live.transact(&request, left, MAX_DEVTOOLS).map(well_formed)
}

/// A DevTools call, and its result.
#[cfg(feature = "coverage-model")]
fn call<T: serde::de::DeserializeOwned>(
    live: &mut Live,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<T, Fault> {
    #[derive(Deserialize)]
    struct Envelope {
        cdp: u64,
    }
    #[derive(Deserialize)]
    struct Reply<T> {
        error: Option<String>,
        result: Option<T>,
    }
    live.node.next += 1;
    let id = live.node.next;
    let request = serde_json::json!({"cdp": id, "method": method, "params": params});
    let line = exchange(live, &request, deadline).map_err(Fault::Worker)?;
    match serde_json::from_slice::<Envelope>(&line) {
        Ok(Envelope { cdp }) if cdp == id => {},
        Ok(Envelope { cdp }) => {
            return Err(Fault::Lost(format!("its reply to DevTools call {id} has id {cdp}")));
        },
        Err(e) => {
            return Err(Fault::Lost(format!(
                "its reply to {method} is not one: {}: {}",
                failure::bounded(&e.to_string()),
                failure::excerpt(&line)
            )));
        },
    }
    let reply: Reply<T> = serde_json::from_slice(&line).map_err(|e| {
        Fault::Reply(format!(
            "its reply to {method} does not read: {}",
            failure::bounded(&e.to_string())
        ))
    })?;
    match (reply.error, reply.result) {
        (Some(error), _) => {
            Err(Fault::Reply(format!("{method} failed: {}", failure::bounded(&error))))
        },
        (None, Some(result)) => Ok(result),
        (None, None) => Err(Fault::Reply(format!("its reply to {method} has no result"))),
    }
}

/// Before a request to a Node worker: when the process is fresh, start coverage (with
/// the `coverage-model` feature), load the module and take the table of what it
/// defined; before a later one, check the worker is free. All of it within `limit`.
/// A no-op for other workers.
pub(super) fn prepare(
    live: &mut Live,
    spec: &WorkerSpec,
    limit: Duration,
) -> Result<(), FailureKind> {
    if !spec.node {
        return Ok(());
    }
    let deadline = super::later(limit);
    let fresh = !live.node.loaded;
    if fresh {
        live.node.loaded = true;
        #[cfg(feature = "coverage-model")]
        {
            let started = cover::start(live, deadline);
            give_up_on(live, started, limit)?;
            if live.node.lost.is_none() {
                live.node.coverage = Some(cover::Tracker::new(cover::resolve(spec.cwd.as_deref())));
            }
        }
        let line = exchange(live, &serde_json::json!({"load": 1}), deadline)
            .map_err(|kind| whole(kind, limit))?;
        #[derive(Deserialize)]
        struct Loaded {
            load: bool,
        }
        if !matches!(serde_json::from_slice::<Loaded>(&line), Ok(Loaded { load: true })) {
            return Err(FailureKind::Protocol {
                detail: format!(
                    "its reply to load is not {{\"load\":true}}: {}",
                    failure::excerpt(&line)
                ),
            });
        }
    }
    #[cfg(feature = "coverage-model")]
    if live.node.coverage.is_some() {
        // Once loaded, the functions the module defined go in the table; before a
        // later request, a round trip shows the worker is free (work an earlier input
        // left running would hold it up here, which is no failure of this request).
        // What ran since the last request the relay takes itself, in the turn it
        // calls the function, and sends with the next take, its counts zeroed.
        let step = if fresh {
            cover::take(live, deadline, false).map(|_| ())
        } else {
            call::<Value>(live, "Profiler.enable", serde_json::json!({}), deadline).map(|_| ())
        };
        give_up_on(live, step, limit)?;
    }
    Ok(())
}

/// A coverage step before a request: a failed call ends this process's coverage, and
/// anything worse is the worker's failure.
#[cfg(feature = "coverage-model")]
fn give_up_on(
    live: &mut Live,
    step: Result<(), Fault>,
    limit: Duration,
) -> Result<(), FailureKind> {
    match step {
        Ok(()) => Ok(()),
        Err(Fault::Reply(why)) => {
            live.node.coverage = None;
            live.node.lost = Some(why);
            Ok(())
        },
        Err(Fault::Worker(kind)) => Err(whole(kind, limit)),
        Err(Fault::Lost(detail)) => Err(FailureKind::Protocol { detail }),
    }
}

/// A request's coverage, after its reply.
#[cfg_attr(not(feature = "coverage-model"), allow(dead_code))]
pub(super) enum Covered {
    /// In the wire format: the reply's own `ephyra` key for a worker that is not Node,
    /// what V8 took for one that is.
    Wire(Option<Value>),
    /// Lost, for this reason; the worker goes on.
    Missing(String),
}

/// After a reply: the request's coverage. An error says what the worker did that ends
/// it (it crashed after its reply, say), and leaves it to be torn down.
pub(super) fn coverage(
    live: &mut Live,
    ephyra: Option<Value>,
    limit: Duration,
) -> Result<Covered, String> {
    #[cfg(feature = "coverage-model")]
    {
        if live.node.coverage.is_some() {
            return match cover::take(live, super::later(limit), true) {
                Ok(wire) => Ok(Covered::Wire(Some(wire))),
                Err(fault) => {
                    match fault.after_reply(limit) {
                        Ok(what) => Err(what),
                        Err(why) => {
                            live.node.coverage = None;
                            live.node.lost = Some(why.clone());
                            Ok(Covered::Missing(why))
                        },
                    }
                },
            };
        }
        if let Some(lost) = &live.node.lost {
            return Ok(Covered::Missing(format!("the worker's coverage was lost earlier: {lost}")));
        }
    }
    let _ = (live, limit);
    Ok(Covered::Wire(ephyra))
}

#[cfg(feature = "coverage-model")]
mod cover {
    use std::{
        collections::{
            BTreeMap,
            HashMap,
        },
        path::{
            Component,
            Path,
            PathBuf,
        },
        time::Instant,
    };

    use {
        super::{
            Fault,
            Live,
            call,
        },
        crate::coverage::v8::{
            Function,
            Script,
        },
        serde::Deserialize,
        serde_json::{
            Value,
            json,
        },
    };

    /// The longest script id kept: V8's are decimal numbers.
    const MAX_ID: usize = 20;
    /// The most scripts one worker process may have tracked, or failed to.
    const MAX_SCRIPTS: usize = 100_000;
    /// The most lines of code of all scripts one worker process may have tracked.
    const MAX_LINES: usize = 4_000_000;
    /// The most counters one worker process numbers: twice what the wire source's table
    /// takes by default, past which it stops following the numbering anyway.
    const MAX_COUNTERS: usize = 2_000_000;
    /// As the wire source bounds them: a file name's bytes, a function name's, and
    /// the lines one table entry may span.
    const MAX_PATH: usize = 4096;
    const MAX_NAME: usize = 1024;
    const MAX_SPAN: u32 = 1 << 16;

    #[derive(Deserialize)]
    struct Taken {
        result: Vec<ScriptCoverage>,
    }

    #[derive(Deserialize)]
    struct ScriptCoverage {
        #[serde(rename = "scriptId")]
        id: String,
        url: String,
        functions: Vec<Function>,
    }

    #[derive(Deserialize)]
    struct Source {
        #[serde(rename = "scriptSource")]
        text: String,
    }

    /// A script whose lines are tracked.
    struct Tracked {
        file: usize,
        module: String,
        script: Script,
        /// Per line of code, its counter once a function owns it.
        counters: Vec<Option<usize>>,
    }

    /// The worker's working directory as V8 names its scripts: absolute, symbolic
    /// links resolved (a relative `cwd` is below this process's, as `node` starts in
    /// it; none is this process's own).
    pub(super) fn resolve(cwd: Option<&Path>) -> PathBuf {
        let here = std::env::current_dir().unwrap_or_default();
        let cwd = cwd.map_or_else(|| here.clone(), |cwd| here.join(cwd));
        cwd.canonicalize().unwrap_or(cwd)
    }

    /// What one worker process's coverage was mapped to: its numbering, as the wire
    /// format has it.
    pub(super) struct Tracker {
        cwd: PathBuf,
        /// By script id; `None` for one whose source V8 did not give.
        scripts: HashMap<String, Option<Tracked>>,
        files: HashMap<String, usize>,
        lines: usize,
        counters: usize,
        /// Table additions not sent yet.
        new_files: Vec<String>,
        table: Vec<Value>,
        described: bool,
    }

    impl Tracker {
        pub(super) fn new(cwd: PathBuf) -> Self {
            Tracker {
                cwd,
                scripts: HashMap::new(),
                files: HashMap::new(),
                lines: 0,
                counters: 0,
                new_files: Vec::new(),
                table: Vec::new(),
                described: false,
            }
        }

        /// The path of a script the coverage tracks, from its URL: a `file:` URL
        /// outside `node_modules`.
        fn path_of(url: &str) -> Option<String> {
            let rest = url.strip_prefix("file://")?;
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            // A query or a fragment (a loader's cache key) is not the file's.
            let rest = rest.split(['?', '#']).next().unwrap_or(rest);
            if !rest.starts_with('/') {
                return None;
            }
            let path = percent_decode(rest)?;
            let tracked = path.len() <= MAX_PATH
                && Path::new(&path)
                    .components()
                    .all(|c| c != Component::Normal("node_modules".as_ref()));
            tracked.then_some(path)
        }

        /// The module name of `path`: its components below the working directory (or
        /// from the root), `::`-separated, without the extension.
        fn module_of(&self, path: &str) -> String {
            let path = Path::new(path);
            let below = path.strip_prefix(&self.cwd).unwrap_or(path);
            let mut parts: Vec<String> = below
                .components()
                .filter_map(|c| {
                    match c {
                        Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                        _ => None,
                    }
                })
                .collect();
            if let Some(last) = parts.last_mut()
                && let Some((stem, _)) = last.rsplit_once('.')
                && !stem.is_empty()
            {
                *last = stem.to_string();
            }
            parts.join("::")
        }

        /// A table entry's function name, within the wire source's bound.
        fn name(module: &str, function: &str) -> String {
            let function = if function.is_empty() {
                "<anonymous>".to_string()
            } else {
                function.replace('.', "::")
            };
            let mut name =
                if module.is_empty() { function } else { format!("{module}::{function}") };
            if name.len() > MAX_NAME {
                let mut end = MAX_NAME;
                while !name.is_char_boundary(end) {
                    end -= 1;
                }
                name.truncate(end);
            }
            name
        }

        /// Map one script's coverage: number the lines of functions seen for the first
        /// time, and, when `hits`, add what ran.
        fn map(
            &mut self,
            tracked: &mut Tracked,
            functions: &[Function],
            hits: Option<&mut Vec<Value>>,
        ) {
            // Lines of code no function owned yet go to the outermost function around
            // them, in the order the functions came, a line once.
            let mut owned: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
            for (line, function) in tracked.script.owners(functions) {
                if tracked.counters[line].is_none() {
                    owned.entry(function).or_default().push(line);
                }
            }
            for (function, lines) in owned {
                if self.counters.saturating_add(lines.len()) > MAX_COUNTERS {
                    break;
                }
                let name = Tracker::name(&tracked.module, &functions[function].name);
                // An entry spans fewer than MAX_SPAN lines, as the wire source requires.
                let mut chunk: Vec<u32> = Vec::new();
                for line in lines {
                    let number = tracked.script.lines()[line];
                    if chunk.first().is_some_and(|&first| number - first >= MAX_SPAN) {
                        self.table.push(json!([tracked.file, name, std::mem::take(&mut chunk)]));
                    }
                    chunk.push(number);
                    tracked.counters[line] = Some(self.counters);
                    self.counters += 1;
                }
                self.table.push(json!([tracked.file, name, chunk]));
            }
            if let Some(hits) = hits {
                for (line, count) in tracked.script.counts(functions) {
                    if let Some(counter) = tracked.counters[line]
                        && count > 0
                    {
                        hits.push(json!([counter, count]));
                    }
                }
            }
        }
    }

    /// `%XX`-decoded `text`, when it is UTF-8 and every escape is whole.
    fn percent_decode(text: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex =
                    text.get(i + 1..i + 3).filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).ok()
    }

    /// Start V8 coverage, and the debugger for script sources, never pausing.
    pub(super) fn start(live: &mut Live, deadline: Instant) -> Result<(), Fault> {
        call::<Value>(live, "Profiler.enable", json!({}), deadline)?;
        let precise = json!({"callCount": true, "detailed": true});
        call::<Value>(live, "Profiler.startPreciseCoverage", precise, deadline)?;
        call::<Value>(live, "Debugger.enable", json!({}), deadline)?;
        call::<Value>(live, "Debugger.setSkipAllPauses", json!({"skip": true}), deadline)?;
        Ok(())
    }

    /// Take the coverage since the last take, and map it: when `hits`, the `ephyra`
    /// key of a reply in the wire format, with the table added since the last one and
    /// what ran; else nothing, the table waiting for the next.
    pub(super) fn take(live: &mut Live, deadline: Instant, hits: bool) -> Result<Value, Fault> {
        let taken: Taken = call(live, "Profiler.takePreciseCoverage", json!({}), deadline)?;
        let Some(mut tracker) = live.node.coverage.take() else {
            return Ok(Value::Null);
        };
        let mut ran = Vec::new();
        for script in taken.result {
            // Only scripts the coverage tracks, under ids shaped as V8's, are kept.
            let Some(path) = Tracker::path_of(&script.url) else {
                continue;
            };
            if script.id.len() > MAX_ID || !script.id.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let tracked = match tracker.scripts.remove(&script.id) {
                Some(tracked) => tracked,
                None if tracker.scripts.len() >= MAX_SCRIPTS => continue,
                None => {
                    match track(live, &mut tracker, &script, path, deadline) {
                        Ok(tracked) => tracked,
                        Err(fault) => {
                            live.node.coverage = Some(tracker);
                            return Err(fault);
                        },
                    }
                },
            };
            let tracked = tracked.map(|mut tracked| {
                tracker.map(&mut tracked, &script.functions, hits.then_some(&mut ran));
                tracked
            });
            tracker.scripts.insert(script.id, tracked);
        }
        if !hits {
            // The table waits for the next reply.
            live.node.coverage = Some(tracker);
            return Ok(Value::Null);
        }
        let mut cov = serde_json::Map::new();
        if !tracker.described {
            tracker.described = true;
            cov.insert(
                "source".into(),
                json!({"name": "node (block counts)", "counts": true, "novelty": false}),
            );
        }
        cov.insert("files".into(), std::mem::take(&mut tracker.new_files).into());
        cov.insert("t".into(), std::mem::take(&mut tracker.table).into());
        cov.insert("h".into(), ran.into());
        live.node.coverage = Some(tracker);
        Ok(json!({"cov": cov}))
    }

    /// A script seen for the first time, at `path`: its source and lines, or `None`
    /// when V8 does not give its source or the process's line budget is spent.
    fn track(
        live: &mut Live,
        tracker: &mut Tracker,
        script: &ScriptCoverage,
        path: String,
        deadline: Instant,
    ) -> Result<Option<Tracked>, Fault> {
        if tracker.lines >= MAX_LINES {
            return Ok(None);
        }
        let source = match call::<Source>(
            live,
            "Debugger.getScriptSource",
            json!({"scriptId": script.id}),
            deadline,
        ) {
            Ok(source) => source,
            Err(Fault::Reply(_)) => return Ok(None),
            Err(fault) => return Err(fault),
        };
        // The budget is checked before the lines are kept, not after.
        let most = source.text.bytes().filter(|&b| b == b'\n').count() + 1;
        if tracker.lines.saturating_add(most) > MAX_LINES {
            return Ok(None);
        }
        let lines = Script::new(&source.text);
        tracker.lines += lines.lines().len();
        let file = match tracker.files.get(&path) {
            Some(&file) => file,
            None => {
                let file = tracker.files.len();
                tracker.files.insert(path.clone(), file);
                tracker.new_files.push(path.clone());
                file
            },
        };
        let counters = vec![None; lines.lines().len()];
        Ok(Some(Tracked { file, module: tracker.module_of(&path), script: lines, counters }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// s4b's target, verbatim: the spike's line sets are the reference.
        const TARGET: &str = "\
// Code under test (a separate module, as a real target would be).
exports.classify = function (x) {
  if (x.length === 0) return 'empty';
  if (/^\\d+$/.test(x)) {
    return x.length > 3 ? 'bignum' : 'num';
  }
  if (x.includes('@')) {
    return x.endsWith('.com') ? 'email.com' : 'email';
  }
  if (x.startsWith('http')) {
    try { return 'url:' + new URL(x).protocol; } catch { return 'badurl'; }
  }
  const p = x.split('.');
  if (p.length === 4) {
    for (const n of p) {
      if (!/^\\d+$/.test(n)) return 'other';
      if (Number(n) > 255) return 'bad4';
    }
    return 'ip4';
  }
  return x.length > 30 ? 'long' : 'other';
};
";

        /// The spike's twelve shapes and the lines each ran (s4b-node-v8-lines.log).
        const SHAPES: &[(&str, &str, &[u32])] = &[
            ("http://x/y", "url:http:", &[3, 4, 7, 10, 11]),
            ("12345", "bignum", &[3, 4, 5]),
            ("http://bad u", "badurl", &[3, 4, 7, 10, 11]),
            ("x", "other", &[3, 4, 7, 10, 13, 14, 21]),
            ("", "empty", &[3]),
            ("12", "num", &[3, 4, 5]),
            ("300.1.1.1", "bad4", &[3, 4, 7, 10, 13, 14, 15, 16, 17]),
            ("a.b.c.d", "other", &[3, 4, 7, 10, 13, 14, 15, 16]),
            ("a@b", "email", &[3, 4, 7, 8]),
            ("a@b.com", "email.com", &[3, 4, 7, 8]),
            ("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", "long", &[3, 4, 7, 10, 13, 14, 21]),
            ("1.2.3.4", "ip4", &[3, 4, 7, 10, 13, 14, 15, 16, 17, 19]),
        ];

        fn node_ready() -> bool {
            let ok = std::process::Command::new("node")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success());
            if !ok {
                eprintln!("skipping the Node worker test: no node on PATH");
            }
            ok
        }

        /// `(file name, line)` of each counter a delta hit, by the model.
        fn lines_hit(
            model: &crate::coverage::Model,
            delta: &crate::coverage::Delta,
        ) -> std::collections::BTreeSet<(String, u32)> {
            let map = model.map().expect("a line table has a map");
            let mut out = std::collections::BTreeSet::new();
            for (index, function) in model.functions().iter().enumerate() {
                let regions = &model.mapped(index).expect("regions").regions;
                for (i, counter) in function.counters.clone().enumerate() {
                    if delta.touches(counter) {
                        let file = &map.files()[regions[i].file];
                        let name = Path::new(file).file_name().unwrap().to_string_lossy();
                        out.insert((name.into_owned(), regions[i].start_line));
                    }
                }
            }
            out
        }

        /// Under a real `node`: each input's lines are exactly what s4b measured, every
        /// repeat the same, and nothing the module's body ran is any input's.
        #[test]
        fn a_node_worker_reports_each_requests_lines() {
            use crate::coverage::{
                CaseCoverage,
                CoverageSource,
            };
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("target.js"), TARGET).unwrap();
            std::fs::write(
                dir.path().join("harness.js"),
                "const t = require('./target.js');\nconsole.log('loaded');\nmodule.exports = (x) => {\n  return t.classify(x);\n};\n",
            )
            .unwrap();
            let spec =
                crate::worker::WorkerSpec::node("harness.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            source.start_run();
            for round in 0..3 {
                for &(input, output, lines) in SHAPES {
                    assert!(source.begin_case().is_empty(), "nothing between inputs");
                    let got: String = worker.call(&input).unwrap_or_else(|f| f.fail());
                    assert_eq!(got, output, "{input:?}");
                    let delta = match source.end_case() {
                        CaseCoverage::Hits(delta) => delta,
                        CaseCoverage::Missing(why) => {
                            panic!("missing coverage for {input:?}: {why}")
                        },
                    };
                    let hit = lines_hit(&source.model(), &delta);
                    let target: Vec<u32> =
                        hit.iter().filter(|(f, _)| f == "target.js").map(|&(_, l)| l).collect();
                    assert_eq!(target, lines, "{input:?} in round {round}");
                    // The harness's function ran, line 4; its body (lines 1 to 3, the
                    // function starting after line 3's first character) ran at load,
                    // which is no input's.
                    let harness: Vec<u32> =
                        hit.iter().filter(|(f, _)| f == "harness.js").map(|&(_, l)| l).collect();
                    assert_eq!(harness, [4], "{input:?}");
                }
            }
            assert_eq!(source.info().name, "node (block counts)");
            assert!(source.info().has_counts);
            assert!(source.health().is_empty(), "{:?}", source.health());
            assert_eq!(worker.stats().spawns, 1);
            assert!(worker.warnings().is_empty(), "{:?}", worker.warnings());
        }

        const INTERVAL: &str = "\
let n = 0;
function leak() {
  n += 1;
}
module.exports = (input) => {
  if (input === 'start') {
    setInterval(leak, 1);
  }
  return 1;
};
";

        /// An interval a request starts fires at any moment between requests, as
        /// close to their start and end as it likes: its lines (3) are no request's.
        #[test]
        fn an_interval_between_requests_is_no_requests() {
            use crate::coverage::{
                CaseCoverage,
                CoverageSource,
            };
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("tick.js"), INTERVAL).unwrap();
            let spec = crate::worker::WorkerSpec::node("tick.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            let mut run = |input: &str| {
                source.begin_case();
                let got: u32 = worker.call(&input).unwrap_or_else(|f| f.fail());
                assert_eq!(got, 1);
                match source.end_case() {
                    CaseCoverage::Hits(delta) => {
                        lines_hit(&source.model(), &delta)
                            .into_iter()
                            .map(|(_, l)| l)
                            .collect::<Vec<_>>()
                    },
                    CaseCoverage::Missing(why) => panic!("missing coverage for {input:?}: {why}"),
                }
            };
            assert_eq!(run("start"), [6, 7, 9]);
            for i in 0..30u64 {
                std::thread::sleep(std::time::Duration::from_micros(300 * (i % 7)));
                assert_eq!(run("plain"), [6, 9], "call {i}");
            }
        }

        /// What runs as the output is turned into JSON (a `toJSON`) is the request's.
        #[test]
        fn to_json_is_the_requests() {
            use crate::coverage::{
                CaseCoverage,
                CoverageSource,
            };
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("r.js"),
                "class R {\n  constructor(x) {\n    this.x = x;\n  }\n  toJSON() {\n    if \
                 (this.x > 1) {\n      return 'big';\n    }\n    return 'small';\n  }\n}\n\
                 module.exports = (x) => {\n  return new R(x);\n};\n",
            )
            .unwrap();
            let spec = crate::worker::WorkerSpec::node("r.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            let mut run = |input: u32| {
                source.begin_case();
                let _: String = worker.call(&input).unwrap_or_else(|f| f.fail());
                match source.end_case() {
                    CaseCoverage::Hits(delta) => {
                        lines_hit(&source.model(), &delta)
                            .into_iter()
                            .map(|(_, l)| l)
                            .collect::<Vec<_>>()
                    },
                    CaseCoverage::Missing(why) => panic!("missing coverage for {input}: {why}"),
                }
            };
            assert_eq!(run(1), [2, 3, 5, 6, 9, 13]);
            assert_eq!(run(2), [2, 3, 5, 6, 7, 13]);
        }

        /// A script a timer loads between requests puts all its functions in the table,
        /// those never called too: `b` is unreached, not unknown.
        #[test]
        fn a_script_loaded_between_requests_is_in_the_table() {
            use crate::coverage::CoverageSource;
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("m.js"),
                "let lazy;\nmodule.exports = (input) => {\n  if (input === 'load') {\n    \
                 setTimeout(() => {\n      lazy = require('./lazy.js');\n    }, 0);\n  }\n  \
                 if (input === 'call') {\n    return lazy.a();\n  }\n  return 1;\n};\n",
            )
            .unwrap();
            std::fs::write(
                dir.path().join("lazy.js"),
                "exports.a = () => {\n  return 1;\n};\nexports.b = () => {\n  return 2;\n};\n",
            )
            .unwrap();
            let spec = crate::worker::WorkerSpec::node("m.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            for input in ["load", "plain", "call"] {
                source.begin_case();
                let got: u32 = worker.call(&input).unwrap_or_else(|f| f.fail());
                assert_eq!(got, 1);
                source.end_case();
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let model = source.model();
            let mut names: Vec<&str> = model.functions().iter().map(|f| f.name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["lazy::exports::a", "lazy::exports::b", "m::module::exports"]);
        }

        const CLASSES: &str = "\
class A {
  x = 1;
  m(y) {
    return y + this.x;
  }
  static s() {
    return 2;
  }
}
let leaked = 0;
function leak() {
  leaked += 1;
}
module.exports = (input) => {
  if (input === 'timer') {
    setTimeout(leak, 20);
  }
  return new A().m(1);
};
";

        /// A class's methods own their lines, not the synthetic function V8 makes of
        /// its fields (whose range is the whole class body); and a timer a request
        /// leaves behind, which fires before the next request, is no request's.
        #[test]
        fn methods_own_their_lines_and_timers_are_no_requests() {
            use crate::coverage::{
                CaseCoverage,
                CoverageSource,
            };
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("cls.js"), CLASSES).unwrap();
            let spec = crate::worker::WorkerSpec::node("cls.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            let mut run = |input: &str| {
                assert!(source.begin_case().is_empty(), "nothing between inputs");
                let got: u32 = worker.call(&input).unwrap_or_else(|f| f.fail());
                assert_eq!(got, 2);
                match source.end_case() {
                    CaseCoverage::Hits(delta) => {
                        lines_hit(&source.model(), &delta)
                            .into_iter()
                            .map(|(_, l)| l)
                            .collect::<Vec<_>>()
                    },
                    CaseCoverage::Missing(why) => panic!("missing coverage for {input:?}: {why}"),
                }
            };
            assert_eq!(run("timer"), [3, 4, 15, 16, 18]);
            // The timer fires now, between the requests.
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(run("plain"), [3, 4, 15, 18], "lines 11 and 12, leak's, are no request's");
            let model = source.model();
            let mut owners: Vec<(String, Vec<u32>)> = Vec::new();
            for (index, function) in model.functions().iter().enumerate() {
                let lines =
                    model.mapped(index).unwrap().regions.iter().map(|r| r.start_line).collect();
                owners.push((function.name.clone(), lines));
            }
            owners.sort();
            // Line 2, a field, and line 6, `static s()` before s's own range, are no
            // function's.
            let expected = [
                ("cls::leak", vec![11, 12]),
                ("cls::m", vec![3, 4]),
                ("cls::module::exports", vec![15, 16, 18]),
                ("cls::s", vec![7]),
            ];
            let expected: Vec<(String, Vec<u32>)> =
                expected.into_iter().map(|(n, l)| (n.to_string(), l)).collect();
            assert_eq!(owners, expected);
        }

        /// Lone surrogates read as U+FFFD: in V8's function names (here an object's
        /// method named by one) and in outputs (half of an astral character).
        #[test]
        fn lone_surrogates_do_not_break_the_protocol() {
            use crate::coverage::{
                CaseCoverage,
                CoverageSource,
            };
            if !node_ready() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let module = "const o = {\n  '\\ud800'(x) {\n    return x;\n  },\n};\nmodule.exports = \
                          (x) => {\n  return [o['\\ud800'](x), '\u{1f600}'.slice(0, 1)];\n};\n";
            std::fs::write(dir.path().join("lone.js"), module).unwrap();
            let spec = crate::worker::WorkerSpec::node("lone.js").cwd(dir.path()).state_dir(None);
            let mut worker = crate::worker::Worker::spawn(spec).unwrap_or_else(|f| f.fail());
            let source = std::sync::Arc::clone(&worker.coverage);
            source.begin_case();
            let got: (u32, String) = worker.call(&5).unwrap_or_else(|f| f.fail());
            assert_eq!(got, (5, "\u{fffd}".to_string()));
            let CaseCoverage::Hits(delta) = source.end_case() else {
                panic!("missing coverage");
            };
            let lines: Vec<u32> =
                lines_hit(&source.model(), &delta).into_iter().map(|(_, l)| l).collect();
            assert_eq!(lines, [2, 3, 7]);
            assert!(source.model().functions().iter().any(|f| f.name == "lone::\u{fffd}"));
            assert_eq!(worker.stats().spawns, 1);
        }

        #[test]
        fn well_formed_replaces_lone_surrogates_only() {
            let w = |s: &str| {
                String::from_utf8(super::super::well_formed(s.as_bytes().to_vec())).unwrap()
            };
            assert_eq!(w(r#""\ud800""#), r#""\ufffd""#);
            assert_eq!(w(r#""\udc00\ud83d""#), r#""\ufffd\ufffd""#);
            assert_eq!(w(r#""\ud83d\ude00""#), r#""\ud83d\ude00""#, "a pair is kept");
            assert_eq!(w(r#""\\ud800""#), r#""\\ud800""#, "an escaped backslash");
            assert_eq!(w(r#""\u0041\ud800x""#), r#""\u0041\ufffdx""#);
            assert_eq!(w(r#""\ud80""#), r#""\ud80""#, "not an escape: left to the parser");
            assert_eq!(w("plain \\"), "plain \\");
        }

        #[test]
        fn scripts_are_named_by_their_file() {
            assert_eq!(Tracker::path_of("file:///w/a%20b.js").as_deref(), Some("/w/a b.js"));
            assert_eq!(Tracker::path_of("file://localhost/w/a.js").as_deref(), Some("/w/a.js"));
            for url in [
                "node:internal/x",
                "",
                "[eval]",
                "file:///w/node_modules/p/i.js",
                "file://host/w/a.js",
                "file:///w/%zz.js",
                "file:///w/%ff.js",
                "file:///w/%2",
            ] {
                assert_eq!(Tracker::path_of(url), None, "{url}");
            }
            let tracker = Tracker::new("/w".into());
            assert_eq!(tracker.module_of("/w/lib/parse.js"), "lib::parse");
            assert_eq!(tracker.module_of("/elsewhere/x.mjs"), "elsewhere::x");
            assert_eq!(tracker.module_of("/w/.hidden"), ".hidden");
            // The working directory is resolved as V8 resolves the scripts in it.
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().canonicalize().unwrap();
            std::os::unix::fs::symlink(&real, real.join("link")).unwrap();
            assert_eq!(resolve(Some(&real.join("link"))), real);
            assert_eq!(resolve(None), std::env::current_dir().unwrap().canonicalize().unwrap());
            let below = std::env::current_dir().unwrap().canonicalize().unwrap().join("src");
            assert_eq!(resolve(Some(Path::new("src"))), below);
            assert_eq!(Tracker::name("lib::parse", "A.m"), "lib::parse::A::m");
            assert_eq!(Tracker::name("m", ""), "m::<anonymous>");
            let long = Tracker::name("m", &"é".repeat(MAX_NAME));
            assert!(long.len() <= MAX_NAME && long.len() > MAX_NAME - 2);
        }

        #[test]
        fn long_functions_are_split_and_closures_fold_into_their_function() {
            let mut tracker = Tracker::new("/w".into());
            let source = format!("function f() {{\n{}}}\n", "  x;\n".repeat(70_000));
            let len = source.len() as u64;
            let script = Script::new(&source);
            let n = script.lines().len();
            let mut tracked =
                Tracked { file: 0, module: "m".into(), script, counters: vec![None; n] };
            let f = |name: &str, s, e, c| {
                Function {
                    name: name.into(),
                    ranges: vec![crate::coverage::v8::Block { start: s, end: e, count: c }],
                }
            };
            let functions = [f("", 0, len, 1), f("f", 0, len - 1, 2), f("g", 20, 30, 0)];
            let mut hits = Vec::new();
            tracker.map(&mut tracked, &functions, Some(&mut hits));
            let spans: Vec<(String, usize)> = tracker
                .table
                .iter()
                .map(|e| (e[1].as_str().unwrap().to_string(), e[2].as_array().unwrap().len()))
                .collect();
            // f owns every line, g's too; the first entry stops short of 2^16 lines.
            assert_eq!(spans, [("m::f".into(), 65_536), ("m::f".into(), n - 65_536)]);
            assert_eq!(tracker.counters, n);
            // Lines 3 and 4 (offsets 22 and 27) are in g's range, not taken.
            assert_eq!(hits.len(), n - 2, "{:?}", &hits[..4]);
            // Seen again, nothing is added.
            tracker.table.clear();
            tracker.map(&mut tracked, &functions, None);
            assert!(tracker.table.is_empty());
        }
    }
}
