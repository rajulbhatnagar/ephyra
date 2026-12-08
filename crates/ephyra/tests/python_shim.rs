// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The Python worker `ephyra worker-shim python` writes out, driven by `ephyra::worker`
//! under a real `python3`: its per-request line coverage reaches the report, the
//! targets, the grid (with the file's text, below `source_roots` only) and fault
//! localization, and novelty-only mode says what it cannot do. Skipped, with a notice,
//! without a `python3` of 3.12 or later on `PATH`.
#![cfg(all(feature = "worker", feature = "coverage-model", target_os = "linux"))]

use std::{
    path::Path,
    process::Command,
    sync::Arc,
};

use {
    ephyra::{
        Config,
        Status,
        check,
        config::CoverageTarget,
        gens,
        worker::{
            Env,
            Worker,
            WorkerSpec,
        },
    },
    serde_json::Value,
};

const SHIM: &str = include_str!("../../ephyra-cli/src/ephyra_worker.py");

const TARGET: &str = "\
def classify(x):
    if x < 0:
        return 'negative'
    if x == 7:
        raise ValueError('seven')
    if x > 50:
        return 'large'
    return 'small'


def never_called():
    return 1
";

const WORKER: &str = "\
import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ephyra_worker, target_mod
ephyra_worker.serve(target_mod.classify, targets=[target_mod])
";

/// Whether `python3` on `PATH` has `sys.monitoring`.
fn python_ready() -> bool {
    let ok = Command::new("python3")
        .args(["-c", "import sys; sys.exit(0 if sys.version_info >= (3, 12) else 1)"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping the Python shim test: no python3 >= 3.12 on PATH");
    }
    ok
}

fn setup(dir: &Path) {
    std::fs::write(dir.join("ephyra_worker.py"), SHIM).unwrap();
    std::fs::write(dir.join("target_mod.py"), TARGET).unwrap();
    std::fs::write(dir.join("worker.py"), WORKER).unwrap();
    std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
}

fn spawn(dir: &Path, mode: &str) -> Worker {
    let spec = WorkerSpec::new("python3")
        .args(["worker.py"])
        .cwd(dir)
        .env(Env::clear().set("EPHYRA_SHIM_COVERAGE", mode))
        .state_dir(None)
        .source_roots([dir]);
    Worker::spawn(spec).unwrap_or_else(|f| f.fail())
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
fn the_python_shim_reports_per_request_lines() {
    if !python_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir);
    let mut worker = spawn(dir, "cases");
    let mut config = Config::default()
        .seed(3)
        .tests(300)
        .no_regressions()
        .name("python_shim")
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    config.coverage.targets_file = None;
    // `return 'large'`, line 7.
    config.coverage.targets = vec![CoverageTarget::new("target_mod.py", 7..=7)];
    config.coverage.html = Some(dir.join("grid"));
    let report = check(&config, gens::int(-100i32..=100), move |x| {
        let out: Value = worker.call(&x).unwrap_or_else(|f| f.fail());
        assert!(out.get("exception").is_none(), "{out}");
    });
    let text = report.to_string();
    assert_eq!(report.status, Status::Failed, "{text}");
    let coverage = report.coverage.as_ref().expect("coverage");
    assert_eq!(coverage.source, "python (lines)", "{text}");
    assert!(!coverage.has_counts && !coverage.novelty_only);
    assert_eq!(coverage.missing, Some(0), "{text}");
    assert!(text.contains("  coverage source: python (lines), no counts\n"), "{text}");
    assert!(text.contains("  missing coverage: 0 inputs\n"), "{text}");
    // The process `spawn` started served the whole run.
    assert!(text.contains("  worker: 0 spawns, 0 crashes, 0 timeouts\n"), "{text}");
    assert_eq!(coverage.unreached, ["target_mod::never_called"], "{text}");
    assert!(coverage.counters_hit >= 7, "{text}");
    let target = &coverage.targets[0];
    assert_eq!(target.functions, ["target_mod::classify"], "{text}");
    assert!(target.hits > 0 && target.hits < coverage.inputs, "{text}");
    // Fault localization ranks the function with the raise, the shim's `at` as prior.
    let locate = report.locate.as_ref().expect("fault localization");
    assert_eq!(locate.suspects[0].function, "target_mod::classify", "{text}");
    let data = grid_data(report.coverage_html.as_ref().unwrap());
    let files = data["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{data}");
    assert!(files[0]["path"].as_str().unwrap().ends_with("target_mod.py"));
    assert_eq!(files[0]["source"][0], "def classify(x):", "the text below the root is shown");
}

#[test]
fn novelty_only_mode_says_what_it_cannot_do() {
    if !python_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir);
    let worker = Arc::new(std::sync::Mutex::new(spawn(dir, "novelty")));
    let (source, observer) = {
        let worker = worker.lock().unwrap();
        (worker.coverage_source(), worker.observer())
    };
    let config = Config::default()
        .seed(3)
        .tests(300)
        .no_regressions()
        .name("python_shim_novelty")
        .coverage_source(source)
        .observer(observer);
    let run = |config: &Config| {
        let worker = Arc::clone(&worker);
        check(config, gens::int(-100i32..=100), move |x| {
            let out: Value = worker.lock().unwrap().call(&x).unwrap_or_else(|f| f.fail());
            assert!(out.get("exception").is_none(), "{out}");
        })
    };
    let first = run(&config);
    let text = first.to_string();
    assert_eq!(first.status, Status::Failed, "{text}");
    assert!(
        text.contains("  coverage source: python (lines), no counts, novelty only\n"),
        "{text}"
    );
    assert!(first.locate.is_none(), "{text}");
    assert!(first.health.iter().any(|w| w.kind == "locate_unavailable"), "{text}");
    let a = first.coverage.as_ref().unwrap();
    assert_eq!(a.unreached, ["target_mod::never_called"], "{text}");
    // A second run with the same worker reaches the same lines again: the process that
    // reported them once, to the first run, is replaced by a fresh one.
    let second = run(&config);
    let text = second.to_string();
    let b = second.coverage.as_ref().unwrap();
    assert_eq!(a.counters_hit, b.counters_hit, "{text}");
    assert!(text.contains("  worker: 1 spawns, 0 crashes, 0 timeouts\n"), "{text}");
}

/// What the worker prints before `serve` goes to stderr, not into the protocol; an
/// output JSON cannot carry (NaN) is an exception output; a package target is named
/// with `::` all the way down, given as a relative path or as a module.
#[test]
fn the_shim_keeps_its_protocol_and_names() {
    if !python_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir);
    std::fs::create_dir_all(dir.join("app/sub")).unwrap();
    std::fs::write(dir.join("app/__init__.py"), "").unwrap();
    std::fs::write(dir.join("app/sub/__init__.py"), "").unwrap();
    std::fs::write(dir.join("app/sub/deep.py"), "def g(x):\n    return float('nan') if x else x\n")
        .unwrap();
    // `.` holds the shim too, which never covers itself; its functions are named
    // below the directory's own name.
    let cases = [
        ("w_module.py", "[app]", "app::sub"),
        ("w_path.py", "['app']", "app::sub"),
        ("w_dir.py", "['.']", ""),
    ];
    for (name, targets, filter) in cases {
        std::fs::write(
            dir.join(name),
            format!(
                "import os, sys\nsys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))\n\
                 print('import-time noise')\nimport ephyra_worker, app, app.sub.deep\n\
                 ephyra_worker.serve(app.sub.deep.g, targets={targets})\n"
            ),
        )
        .unwrap();
        let spec =
            WorkerSpec::new("python3").args([name]).cwd(dir).env(Env::clear()).state_dir(None);
        let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
        let source = worker.coverage_source();
        let mut config = Config::default()
            .seed(1)
            .tests(20)
            .no_regressions()
            .name("python_shim_names")
            .coverage_source(source);
        // Matches `app::sub::deep::g` only if the name is `::`-separated.
        config.coverage.filter = filter.into();
        let report = check(&config, gens::bool(), move |x| {
            let out: Value = worker.call(&x).unwrap_or_else(|f| f.fail());
            assert_eq!(out.get("exception").is_some(), x, "{out}");
        });
        let text = report.to_string();
        assert_eq!(report.status, Status::Passed, "{name}: {text}");
        let coverage = report.coverage.as_ref().unwrap();
        if filter.is_empty() {
            // `g`, and `classify` and `never_called` of target_mod.py, unreached.
            assert_eq!(coverage.functions_reached, 1, "{name}: {text}");
            assert_eq!(coverage.unreached.len(), 2, "{name}: {text}");
            assert!(!text.contains("ephyra_worker"), "{name}: {text}");
        } else {
            assert!(coverage.unreached.is_empty(), "{name}: {text}");
            assert!(text.contains("  coverage: 1 of 1 functions"), "{name}: {text}");
        }
    }
}
