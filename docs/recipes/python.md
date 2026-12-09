# Python

A property can drive Python code that runs in a worker process of its own, through
`ephyra::worker`, and read which lines of that code each input ran. The worker is the
Python shim that `ephyra worker-shim python` writes out; it reads the lines through
`sys.monitoring`, so nothing is built instrumented. The tracker, targets, guided search,
fault localization and the coverage grid then work as they do for Rust. Linux only (the
worker driver is), Python 3.12 or later for coverage.

The example below tests a run-length encoder (`"aaab"` -> `"3a1b"`) whose decoder reads
one digit per run.

## 1. Build the target instrumented

Nothing to build. In the test crate's `Cargo.toml`:

```toml
[dev-dependencies]
ephyra = { version = "…", features = ["worker", "coverage-model"] }
serde_json = "1"
```

## 2. The worker

```text
python/rle.py          the code under test
harness/worker.py      the worker
harness/ephyra_worker.py
tests/rle.rs           the property
```

```bash
ephyra worker-shim python --out harness
```

writes `harness/ephyra_worker.py` (`--force` overwrites one that differs). The worker
imports it and the code under test, and serves:

```python
# harness/worker.py
import ephyra_worker
import rle

ephyra_worker.serve(lambda s: rle.decode(rle.encode(s)), targets=[rle])
```

- `serve(handle, targets)` calls `handle` with each request's input, decoded from JSON;
  what it returns is the output, and must serialize to JSON (NaN does not). An
  `Exception` becomes the output `{"exception": "<type>", "message": "<text>"}`, and the
  innermost frame in the targets is where the input failed, for fault localization.
- `targets` are modules, packages (every file below them) or paths whose functions are
  covered. Module and class bodies run at import, before any request, and are not
  covered.
- `EPHYRA_SHIM_COVERAGE`: `cases`, the default, reports each request's lines; `novelty`
  reports each line once per worker process, much cheaper, with no per-input coverage
  and so no fault localization (the report says `novelty only`); each new run then
  starts a fresh worker, a spawn on the `worker:` line. `off` reports none.
  Set it for the worker with `Env::set`, not in the test's own environment, where ephyra
  reads `EPHYRA_*` variables as its settings and warns about this one (`config_env`).

## 3. The property

```rust
// tests/rle.rs
use ephyra::{
    check, gens,
    worker::{Env, Worker, WorkerSpec},
    Config,
};
use serde_json::Value;

#[test]
fn rle_round_trips() {
    let spec = WorkerSpec::new("python3")
        .args(["harness/worker.py"])
        .env(Env::clear().set("PYTHONPATH", "python"))
        .source_roots(["python"]);
    let mut worker = Worker::spawn(spec).unwrap_or_else(|f| f.fail());
    let config = Config::default()
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    let text = gens::string_len(gens::pick_from(vec!['a', 'b']), 0..=30);
    check(&config, text, move |s: String| {
        let out: Value = worker.call(&s).unwrap_or_else(|f| f.fail());
        assert_eq!(out, Value::String(s));
    })
    .assert_passed();
}
```

- The worker's environment is cleared, except `PATH`: set what Python needs
  (`PYTHONPATH` here) with `Env::set`, or pass it on with `Env::pass`. A relative
  `PYTHONPATH` is taken from the worker's working directory (`WorkerSpec::cwd`, by
  default the test's).
- `source_roots` are the directories whose files the coverage grid may show. It has no
  default: without it the grid names files but shows none of their text.
- Take `coverage_source()` and `observer()` before the closure moves the worker.
- Run it: `cargo test --test rle`.

## 4. Check attribution

The failing run's report (abridged):

```text
ephyra: FAILED, property panicked: assertion `left == right` failed
  left: Object {"exception": String("ValueError"), "message": String("invalid literal for int() with base 10: 'b'")}
 right: String("bbbbbbbbbb")
  counterexample: "bbbbbbbbbb"
  coverage source: python (lines), no counts
  missing coverage: 0 inputs
  coverage: 2 of 2 functions reached, 14 of 14 counters
  worker: 0 spawns, 0 crashes, 0 timeouts
  suspects (57 passing and 42 failing runs over 14 regions):
    1. python/rle.py:14-19 in `rle::decode`  ochiai=0.65 delta=0.00  HIGH panic-site (singleton_panic_overlap)
    2. python/rle.py:3-10 in `rle::encode`  ochiai=0.65 delta=0.00  LOW_MEDIUM (default)
```

- `coverage source: python (lines), no counts` says the coverage is the worker's, by
  line, without execution counts.
- `missing coverage: 0 inputs`: every input's lines arrived. More than 0 means some
  replies carried no coverage (the `coverage_missing` health warning says why).
- `coverage:` counts the functions of the targets; check it names the code you meant to
  test.
- `worker: 0 spawns` counts the processes started during the run; 0 means the run kept
  the one `Worker::spawn` started.
- `EPHYRA_COVERAGE_HTML=grid cargo test --test rle` writes `grid/rle_round_trips.html`,
  with the text of the files below `source_roots`.

## 5. Traps

- **Stdout is the protocol.** `serve` keeps the original standard output for replies
  and points file descriptor 1 at stderr, so what the code under test prints goes to
  stderr. Do not write replies yourself.
- **Whatever the worker prints to stderr is persisted.** Its tail is in every worker
  failure's message, and so in the report's text and JSON, in the `ephyra` command's run
  logs under `.ephyra/` and in any log of the test output. Keep secrets out of the
  worker's environment (the cleared default does) and out of what it prints.
- **The program, its arguments and its working directory are the property author's.**
  A recipe that takes any of them from generated input is unsafe: send the input in the
  request, never on the command line.
- **A failed assertion keeps the worker warm.** The property's check runs after `call`
  returned, so the next input (and every shrink candidate) runs in the same process. If
  what one input leaves behind could change another's result, call `worker.recycle()`
  before failing, or set `WorkerSpec::restart(Restart::EveryCase)` (a start per input).
- **No `-I` with `PYTHONPATH`.** `-I` and `-E` make Python ignore `PYTHONPATH`. `-P`
  is fine as long as `ephyra_worker.py` is importable from `PYTHONPATH`.
- **A virtual environment:** make its interpreter the program
  (`WorkerSpec::new(".venv/bin/python")`); nothing else of it needs to be in the
  environment.
- **Deserialize the output into `serde_json::Value`** (or a type that also accepts the
  exception object). A reply whose output does not deserialize into the type asked for
  is a protocol error: the worker is killed and the next call starts a fresh one, which
  the report's `worker:` line shows as spawns.
- **Other threads.** Lines that the worker's other threads run during a request count as
  that request's.
- **Timeouts.** A call waits `WorkerSpec::timeout` (default 10 s); the shim dumps every
  thread's traceback to stderr at 90% of each request's `deadline_ms` (the first request
  to a fresh worker also has the startup timeout), so a timeout's message shows where
  the worker was. A handler that sets its own `faulthandler.dump_traceback_later`
  replaces the shim's.
- **`SystemExit` and `KeyboardInterrupt`** are not caught: `sys.exit()` in the code
  under test ends the worker, a crash.

The ported LiteLLM case study ([`case-studies/litellm/harness`](../../case-studies/litellm/harness))
drives a large Python library this way.
