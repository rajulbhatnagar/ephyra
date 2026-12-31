# Node.js

A property can drive a JavaScript module that runs in a Node worker process, through
`ephyra::worker`, and read which lines each input ran, with block counts. The worker is
a small relay that `WorkerSpec::node` runs with `node -e`: there is no file to write
out. Coverage is V8's own precise coverage, so nothing is built instrumented. Linux only
(the worker driver is); tested with Node 18.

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
js/rle.js              the code under test
harness/harness.js     the module the worker calls
tests/rle.rs           the property
```

```javascript
// harness/harness.js
const rle = require("../js/rle");

module.exports = (s) => rle.decode(rle.encode(s));
```

- The module is CommonJS or an ES module. Its function is `module.exports`, `export
  default`, or a `handle` method of either; it gets the input (decoded from JSON) and
  the request (`id`, `seed`, `deadline_ms`), and what it returns, or a promise resolves
  to, is the output.
- A throw becomes the output `{"exception": name, "message": text}`, and so does an
  output JSON cannot carry (a `BigInt`, NaN, a function, a cycle).
- What the module writes with `console.log` or `process.stdout` goes to stderr.

## 3. The property

```rust
// tests/rle.rs
use ephyra::{
    check, gens,
    worker::{Worker, WorkerSpec},
    Config,
};
use serde_json::Value;

#[test]
fn rle_round_trips() {
    let spec = WorkerSpec::node("harness/harness.js").source_roots(["js", "harness"]);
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

- The module's path is taken from the worker's working directory (`WorkerSpec::cwd`, by
  default the test's), and `node` is looked up in `PATH`.
- `source_roots` are the directories whose files the coverage grid may show. It has no
  default: without it the grid names files but shows none of their text.
- Run it: `cargo test --test rle`.

## 4. Check attribution

The failing run's report (abridged):

```text
ephyra: FAILED, property panicked: assertion `left == right` failed
  left: Object {"exception": String("TypeError"), "message": String("Cannot read properties of undefined (reading 'repeat')")}
 right: String("bbbbbbbbbb")
  counterexample: "bbbbbbbbbb"
  coverage source: node (block counts)
  missing coverage: 0 inputs
  coverage: 2 of 2 functions reached, 14 of 14 counters
  worker: 0 spawns, 0 crashes, 0 timeouts
  suspects (481 passing and 41 failing runs over 14 regions):
    1. js/rle.js:13-19 in `js::rle::decode`  ochiai=0.28 delta=0.01  HIGH (both_metrics_rank_1)
    2. js/rle.js:2-10 in `js::rle::encode`  ochiai=0.28 delta=0.00  LOW_MEDIUM (default)
```

- `coverage source: node (block counts)` says the coverage is V8's, by line, with counts.
- `missing coverage: 0 inputs`: every input's coverage arrived.
- Functions are named by their file's path below the worker's working directory
  (`js::rle::decode`); a closure's lines count as the named function's around it, and a
  function V8 names nothing is `<anonymous>`. The harness's one-line arrow function is
  not in the table: its line starts outside it (at `module.exports`), so it owns no
  line.
- `worker: 0 spawns` means the run kept the process `Worker::spawn` started.

## 5. Traps

- **No port.** The relay speaks the DevTools protocol to an in-process inspector session
  through the worker's own stdin and stdout. It refuses to start when the inspector
  listens on a port; never put `--inspect` in `NODE_OPTIONS`, and know that
  `--inspect-brk` waits with its port open before the relay can refuse it.
- **Whatever the worker prints to stderr is persisted.** Its tail is in every worker
  failure's message, and so in the report's text and JSON, in the `ephyra` command's run
  logs under `.ephyra/` and in any log of the test output.
- **The program, its arguments and its working directory are the property author's.**
  A recipe that takes any of them from generated input is unsafe.
- **What runs outside a request is no input's:** a module's body at load, a timer that
  fires between requests. What runs while an `async` function awaits is its input's.
- **Lines, not branches.** A line takes the count of the innermost block around its
  first character, so the two arms of a one-line ternary are one line. Lines inside a
  block comment or a template literal read as code.
- **Not covered:** scripts without a `file:` URL (`node -e`, `eval`), and everything under
  `node_modules`.
  `static` method header lines and class field initializers belong to no function.
- **Writes straight to file descriptor 1** (`fs.writeSync(1, ...)`) bypass the relay's
  redirect and break the protocol.
- **No failure location yet:** a Node worker does not report where an exception was
  raised, so fault localization ranks by the spectrum alone.
- **Options for `node`** go in `NODE_OPTIONS`, set with `Env::set`: the cleared
  environment passes none from the test process.
- **Deserialize the output into `serde_json::Value`** (or a type that also accepts the
  exception object): an output that does not deserialize is a protocol error, and the
  worker is restarted.
- **A failed assertion keeps the worker warm:** call `worker.recycle()` before failing,
  or use `Restart::EveryCase`, when one input's leftovers could change another's result.
