// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Node workers ([`WorkerSpec::node`](super::WorkerSpec::node)): the relay that runs the
//! module's function, and, with the `coverage-model` feature, V8 block coverage taken
//! after every request over the DevTools protocol, through the same pipes.
//!
//! The relay (`ephyra_worker.js`, run with `node -e`) answers three kinds of line:
//! `{"cdp":n,"method":..,"params":..}` is posted to an in-process `inspector.Session`
//! and answered `{"cdp":n,"result":..}` or `{"cdp":n,"error":".."}`; `{"load":1}`
//! imports the module, after coverage started, and is answered `{"load":true}`; any
//! other line is a request. Nothing listens on a port.
//!
//! Before its first request a fresh worker gets `Profiler.enable`,
//! `Profiler.startPreciseCoverage` (call counts, block coverage), `Debugger.enable`
//! (for `Debugger.getScriptSource`) with every pause skipped (a `debugger` statement
//! would stop the thread the session runs on), then `load`, then a first
//! `Profiler.takePreciseCoverage`: what the module's body ran is nobody's, and only
//! the functions it reports are kept. After each reply the driver takes coverage
//! again (V8 resets the counts each time) and maps it to lines
//! ([`coverage::v8`](crate::coverage::v8)), in the generic wire format.
//!
//! What is covered: every script with a `file:` URL outside `node_modules`. A
//! function's lines are those whose first character lies in it and in no function
//! around it but the module body: a closure's lines are its enclosing function's.

use std::time::Duration;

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

/// The longest DevTools reply read: the coverage of every script, or a script's
/// source.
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
}

/// What went wrong in a DevTools call.
#[cfg(feature = "coverage-model")]
enum Fault {
    /// The worker crashed, timed out or broke the framing: it is gone.
    Worker(FailureKind),
    /// The call failed, or its reply was not what it should be.
    Reply(String),
}

#[cfg(feature = "coverage-model")]
impl Fault {
    fn kind(self) -> FailureKind {
        match self {
            Fault::Worker(kind) => kind,
            Fault::Reply(detail) => FailureKind::Protocol { detail },
        }
    }

    /// What it says after a reply was given: what the worker did.
    fn after_reply(self) -> String {
        match self {
            Fault::Worker(FailureKind::TimedOut { after }) => {
                format!("did not give its coverage within {}", failure::millis(after))
            },
            Fault::Worker(kind) => kind_text(&kind),
            Fault::Reply(detail) => format!("broke the DevTools protocol ({detail})"),
        }
    }
}

#[cfg(feature = "coverage-model")]
fn kind_text(kind: &FailureKind) -> String {
    match kind {
        FailureKind::Protocol { detail } => format!("broke the protocol ({detail})"),
        FailureKind::Spawn(error) => format!("did not start ({error})"),
        FailureKind::Crashed { exit } => format!("{exit}"),
        FailureKind::TimedOut { after } => format!("timed out after {}", failure::millis(*after)),
    }
}

/// One line to the relay, and its reply line.
fn exchange(live: &mut Live, line: &Value, limit: Duration) -> Result<Vec<u8>, FailureKind> {
    let mut request = line.to_string().into_bytes();
    request.push(b'\n');
    live.transact(&request, limit, MAX_DEVTOOLS)
}

/// A DevTools call, and its result.
#[cfg(feature = "coverage-model")]
fn call<T: serde::de::DeserializeOwned>(
    live: &mut Live,
    method: &str,
    params: Value,
    limit: Duration,
) -> Result<T, Fault> {
    #[derive(Deserialize)]
    struct Reply<T> {
        cdp: u64,
        error: Option<String>,
        result: Option<T>,
    }
    live.node.next += 1;
    let id = live.node.next;
    let request = serde_json::json!({"cdp": id, "method": method, "params": params});
    let line = exchange(live, &request, limit).map_err(Fault::Worker)?;
    let reply: Reply<T> = serde_json::from_slice(&line).map_err(|e| {
        Fault::Reply(format!(
            "its reply to {method} is not one: {}: {}",
            failure::bounded(&e.to_string()),
            failure::excerpt(&line)
        ))
    })?;
    if reply.cdp != id {
        return Err(Fault::Reply(format!("its reply to DevTools call {id} has id {}", reply.cdp)));
    }
    match (reply.error, reply.result) {
        (Some(error), _) => {
            Err(Fault::Reply(format!("{method} failed: {}", failure::bounded(&error))))
        },
        (None, Some(result)) => Ok(result),
        (None, None) => Err(Fault::Reply(format!("its reply to {method} has no result"))),
    }
}

/// Before a fresh Node worker's first request: start coverage (with the
/// `coverage-model` feature), then load the module. A no-op for other workers, and once
/// done.
pub(super) fn prepare(
    live: &mut Live,
    spec: &WorkerSpec,
    limit: Duration,
) -> Result<(), FailureKind> {
    if !spec.node || live.node.loaded {
        return Ok(());
    }
    live.node.loaded = true;
    #[cfg(feature = "coverage-model")]
    cover::start(live, limit).map_err(Fault::kind)?;
    let line = exchange(live, &serde_json::json!({"load": 1}), limit)?;
    #[derive(Deserialize)]
    struct Loaded {
        load: bool,
    }
    match serde_json::from_slice::<Loaded>(&line) {
        Ok(Loaded { load: true }) => {},
        _ => {
            return Err(FailureKind::Protocol {
                detail: format!(
                    "its reply to load is not {{\"load\":true}}: {}",
                    failure::excerpt(&line)
                ),
            });
        },
    }
    #[cfg(feature = "coverage-model")]
    {
        let cwd = spec.cwd.clone().unwrap_or_default();
        live.node.coverage = Some(cover::Tracker::new(cwd));
        // What the module's body ran belongs to no request: only its table is kept.
        cover::take(live, limit, false).map_err(Fault::kind)?;
    }
    Ok(())
}

/// After a reply from a Node worker that takes coverage: the coverage of the request,
/// in the wire format, in place of the reply's own `ephyra` key (the relay sends
/// none); `ephyra` as it is for any other worker. An error says what the worker did
/// (it crashed after its reply, say), and leaves it to be torn down.
pub(super) fn coverage(
    live: &mut Live,
    ephyra: Option<Value>,
    limit: Duration,
) -> Result<Option<Value>, String> {
    #[cfg(feature = "coverage-model")]
    if live.node.coverage.is_some() {
        return cover::take(live, limit, true).map(Some).map_err(Fault::after_reply);
    }
    let _ = (live, limit);
    Ok(ephyra)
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
        time::Duration,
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

    /// The most scripts one worker process may have tracked.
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

    /// What one worker process's coverage was mapped to: its numbering, as the wire
    /// format has it.
    pub(super) struct Tracker {
        cwd: PathBuf,
        /// By script id; `None` for a script not tracked.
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
                let hex = text.get(i + 1..i + 3)?;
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
    pub(super) fn start(live: &mut Live, limit: Duration) -> Result<(), Fault> {
        call::<Value>(live, "Profiler.enable", json!({}), limit)?;
        let precise = json!({"callCount": true, "detailed": true});
        call::<Value>(live, "Profiler.startPreciseCoverage", precise, limit)?;
        call::<Value>(live, "Debugger.enable", json!({}), limit)?;
        call::<Value>(live, "Debugger.setSkipAllPauses", json!({"skip": true}), limit)?;
        Ok(())
    }

    /// Take the coverage since the last take, and map it: when `hits`, the `ephyra`
    /// key of a reply in the wire format, with the table added since the last one and
    /// what ran; else nothing, the table waiting for the next.
    pub(super) fn take(live: &mut Live, limit: Duration, hits: bool) -> Result<Value, Fault> {
        let taken: Taken = call(live, "Profiler.takePreciseCoverage", json!({}), limit)?;
        let Some(mut tracker) = live.node.coverage.take() else {
            return Ok(Value::Null);
        };
        let mut ran = Vec::new();
        for script in taken.result {
            let tracked = match tracker.scripts.remove(&script.id) {
                Some(tracked) => tracked,
                None => {
                    match track(live, &mut tracker, &script, limit) {
                        Ok(tracked) => tracked,
                        Err(fault) => {
                            live.node.coverage = Some(tracker);
                            return Err(fault);
                        },
                    }
                },
            };
            if let Some(mut tracked) = tracked {
                tracker.map(&mut tracked, &script.functions, hits.then_some(&mut ran));
                tracker.scripts.insert(script.id, Some(tracked));
            } else if tracker.scripts.len() < MAX_SCRIPTS {
                tracker.scripts.insert(script.id, None);
            }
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

    /// A script seen for the first time: its source and lines when it is tracked.
    fn track(
        live: &mut Live,
        tracker: &mut Tracker,
        script: &ScriptCoverage,
        limit: Duration,
    ) -> Result<Option<Tracked>, Fault> {
        let Some(path) = Tracker::path_of(&script.url) else {
            return Ok(None);
        };
        if tracker.scripts.len() >= MAX_SCRIPTS || tracker.lines >= MAX_LINES {
            return Ok(None);
        }
        let source = match call::<Source>(
            live,
            "Debugger.getScriptSource",
            json!({"scriptId": script.id}),
            limit,
        ) {
            Ok(source) => source,
            // A script whose source V8 does not give is not tracked.
            Err(Fault::Reply(_)) => return Ok(None),
            Err(fault) => return Err(fault),
        };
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
