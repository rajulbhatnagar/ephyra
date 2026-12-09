// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Node workers (`WorkerSpec::node`) under a real `node`: per-request V8 block coverage
//! reaches the report, the targets and the grid (with the file's text, below
//! `source_roots` only); the relay keeps its protocol (ES modules, exceptions, output
//! JSON cannot carry, `console.log`, a `debugger` statement); and a worker that dies
//! after its reply loses that input's coverage only. Skipped, with a notice, without a
//! `node` on `PATH`.
#![cfg(all(feature = "worker", feature = "coverage-model", target_os = "linux"))]

use std::{
    path::Path,
    process::Command,
};

use {
    ephyra::{
        Config,
        Status,
        check,
        config::CoverageTarget,
        gens,
        worker::{
            Worker,
            WorkerSpec,
        },
    },
    serde_json::Value,
};

const TARGET: &str = "\
function classify(x) {
  if (x < 0) {
    return 'negative';
  }
  if (x === 7) throw new RangeError('seven');
  const big = x > 50 ? 'large' : 'small';
  return [1, 2].map((d) => d * x).length ? big : 'none';
}

function neverCalled() {
  return 1;
}

module.exports = { classify, neverCalled };
";

const HARNESS: &str = "\
const { classify } = require('./lib/target.js');
module.exports = function handle(x) {
  return classify(x);
};
";

fn node_ready() -> bool {
    let ok = Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipping the Node worker test: no node on PATH");
    }
    ok
}

fn setup(dir: &Path) {
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/target.js"), TARGET).unwrap();
    std::fs::write(dir.join("harness.js"), HARNESS).unwrap();
    std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
}

fn grid_data(path: &Path) -> Value {
    let html = std::fs::read_to_string(path).unwrap();
    let data = html
        .split("<script id=\"data\" type=\"application/json\">")
        .nth(1)
        .and_then(|rest| rest.split("</script>").next())
        .unwrap();
    serde_json::from_str(data).unwrap()
}

#[test]
fn a_node_worker_reports_block_counts() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir);
    let spec = WorkerSpec::node("harness.js").cwd(dir).state_dir(None).source_roots([dir]);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let mut config = Config::default()
        .seed(3)
        .tests(300)
        .no_regressions()
        .name("node_worker")
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    config.coverage.targets_file = None;
    // `return 'negative';`, line 3.
    config.coverage.targets = vec![CoverageTarget::new("lib/target.js", 3..=3)];
    config.coverage.html = Some(dir.join("grid"));
    let report = check(&config, gens::int(-100i32..=100), move |x| {
        let out: Value = worker.call(&x).unwrap_or_else(|f| f.fail());
        assert!(out.get("exception").is_none(), "{out}");
    });
    let text = report.to_string();
    assert_eq!(report.status, Status::Failed, "{text}");
    let coverage = report.coverage.as_ref().expect("coverage");
    assert_eq!(coverage.source, "node (block counts)", "{text}");
    assert!(coverage.has_counts && !coverage.novelty_only, "{text}");
    assert_eq!(coverage.missing, Some(0), "{text}");
    assert!(text.contains("  coverage source: node (block counts)\n"), "{text}");
    assert!(text.contains("  missing coverage: 0 inputs\n"), "{text}");
    assert!(text.contains("  worker: 0 spawns, 0 crashes, 0 timeouts\n"), "{text}");
    // The module bodies ran at load: no input's, and not in the table.
    assert_eq!(coverage.unreached, ["lib::target::neverCalled"], "{text}");
    assert_eq!(coverage.functions_reached, 2, "{text}");
    let target = &coverage.targets[0];
    assert_eq!(target.functions, ["lib::target::classify"], "{text}");
    assert!(target.hits > 0 && target.hits < coverage.inputs, "{text}");
    let locate = report.locate.as_ref().expect("fault localization");
    assert_eq!(locate.suspects[0].function, "lib::target::classify", "{text}");
    let data = grid_data(report.coverage_html.as_ref().unwrap());
    let files = data["files"].as_array().unwrap();
    let target = files
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with("lib/target.js"))
        .unwrap_or_else(|| panic!("{data}"));
    assert_eq!(target["source"][0], "function classify(x) {", "the text below the root");
}

/// A worker that dies right after its reply, before the driver takes its coverage:
/// the input it answered passes, only its coverage is missing, a fresh worker takes
/// the next one, and the next input's coverage is its own.
#[test]
fn a_worker_that_dies_after_replying_loses_that_inputs_coverage_only() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir);
    std::fs::write(
        dir.join("dying.js"),
        "module.exports = (x) => {\n  if (x === 3) {\n    setImmediate(() => process.exit(9));\n  \
         }\n  return x;\n};\n",
    )
    .unwrap();
    let spec = WorkerSpec::node("dying.js").cwd(dir).state_dir(None);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let config = Config::default()
        .seed(1)
        .tests(40)
        .no_regressions()
        .name("node_worker_dies")
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    let report = check(&config, gens::int(0i32..=5), move |x| {
        let out: i32 = worker.call(&x).unwrap_or_else(|f| f.fail());
        assert_eq!(out, x);
    });
    let text = report.to_string();
    assert_eq!(report.status, Status::Passed, "{text}");
    let coverage = report.coverage.as_ref().unwrap();
    let threes = coverage.missing.unwrap();
    assert!(threes > 0, "{text}");
    assert!(text.contains(&format!("  missing coverage: {threes} inputs\n")), "{text}");
    // Lines 2, 3 and 5 are code; every input ran 2 and 5, and only the 3s, whose
    // coverage is missing, ran 3: it reads as never reached, and no other input took
    // it over.
    assert!(text.contains("  coverage: 1 of 1 functions reached, 2 of 3 counters\n"), "{text}");
}

/// The relay's protocol holds: an ES module's named `handle`, a thrown exception and
/// an output JSON cannot carry (a `BigInt`, NaN, a function) are outputs, what the
/// module prints reaches stderr only, and a `debugger` statement does not stop the
/// worker.
#[test]
fn the_relay_keeps_its_protocol() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("esm.mjs"),
        "console.log('loading');\nexport function handle(x, request) {\n  debugger;\n  \
         console.log('noise', x);\n  if (x === 'throw') throw new TypeError('no');\n  if (x \
         === 'big') return 10n;\n  if (x === 'nan') return [NaN];\n  if (x === 'fn') return \
         () => 1;\n  if (x === 'none') return undefined;\n  return [x, typeof request.seed];\n}\n",
    )
    .unwrap();
    let spec = WorkerSpec::node("esm.mjs").cwd(dir).state_dir(None);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let source = worker.coverage_source();
    let call =
        |worker: &mut Worker, x: &str| -> Value { worker.call(&x).unwrap_or_else(|f| f.fail()) };
    assert_eq!(call(&mut worker, "a"), serde_json::json!(["a", "number"]));
    assert_eq!(
        call(&mut worker, "throw"),
        serde_json::json!({"exception": "TypeError", "message": "no"})
    );
    for not_json in ["big", "nan", "fn"] {
        assert_eq!(call(&mut worker, not_json)["exception"], "TypeError", "{not_json}");
    }
    assert_eq!(call(&mut worker, "none"), Value::Null);
    assert!(worker.warnings().is_empty(), "{:?}", worker.warnings());
    assert_eq!(worker.stats().spawns, 1);
    let config = Config::default().seed(1).tests(10).no_regressions().coverage_source(source);
    let report = check(&config, gens::bool(), move |b| {
        let out = call(&mut worker, if b { "a" } else { "throw" });
        assert!(out.is_array() || out.get("exception").is_some(), "{out}");
    });
    let text = report.to_string();
    assert_eq!(report.status, Status::Passed, "{text}");
    let coverage = report.coverage.as_ref().unwrap();
    assert_eq!(coverage.functions_reached, 1, "{text}");
    assert!(coverage.unreached.is_empty(), "{text}");
}

/// Work an input leaves running (a timer, busy for longer than the timeout) holds up
/// the coverage taken before the next request: that is no failure of the next input,
/// which a fresh worker answers. And a thrown object without a prototype is an output.
#[test]
fn what_an_input_leaves_running_is_not_the_next_inputs_timeout() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("busy.js"),
        "module.exports = x => {\n  if (x === 1) setTimeout(() => { const t = Date.now(); \
         while (Date.now() - t < 3000); }, 100);\n  if (x === 3) throw Object.create(null);\n  \
         return x;\n};\n",
    )
    .unwrap();
    let spec = WorkerSpec::node("busy.js")
        .cwd(dir.path())
        .state_dir(None)
        .timeout(std::time::Duration::from_millis(500));
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let _source = worker.coverage_source();
    assert_eq!(worker.call::<_, u32>(&1).unwrap_or_else(|f| f.fail()), 1);
    // The timer fires after that request's coverage was taken, before the next request.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(worker.call::<_, u32>(&2).unwrap_or_else(|f| f.fail()), 2);
    assert_eq!(worker.stats().spawns, 2, "{:?}", worker.warnings());
    assert!(
        worker.warnings().iter().any(|w| w.contains("answered by a fresh worker")),
        "{:?}",
        worker.warnings()
    );
    let thrown: Value = worker.call(&3).unwrap_or_else(|f| f.fail());
    assert_eq!(thrown["exception"], "object", "{thrown}");
}

/// A Node worker's coverage is V8's; asking for LLVM's too is refused at spawn.
#[cfg(feature = "coverage")]
#[test]
fn a_node_worker_takes_no_llvm_coverage() {
    let spec = WorkerSpec::node("m.js").llvm_coverage("node").state_dir(None);
    let Err(failure) = Worker::spawn(spec) else {
        panic!("a Node worker with LLVM coverage was spawned");
    };
    assert!(failure.to_string().contains("takes no llvm_coverage"), "{failure}");
}

/// A CommonJS object's `handle` is called as a method: `this` is the object.
#[test]
fn a_handle_method_keeps_its_object() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("obj.js"),
        "module.exports = { k: 1, handle(x) { return this.k + x; } };\n",
    )
    .unwrap();
    let spec = WorkerSpec::node("obj.js").cwd(dir.path()).state_dir(None);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    assert_eq!(worker.call::<_, u32>(&1).unwrap_or_else(|f| f.fail()), 2);
}

/// A module that does not export a function is a crash of the first request, with
/// what node said.
#[test]
fn a_module_without_a_function_is_reported() {
    if !node_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("three.js"), "module.exports = 3;\n").unwrap();
    let spec = WorkerSpec::node("three.js").cwd(dir.path()).state_dir(None);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let failure = worker.call::<_, Value>(&1).unwrap_err();
    let message = failure.to_string();
    assert!(message.contains("exited with code 1"), "{message}");
    assert!(message.contains("exports no function"), "{message}");
}
