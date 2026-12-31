# C, C++ or Rust in a child process

A property can drive a program built with LLVM's coverage instrumentation that runs as a
worker process, through `ephyra::worker`, and read the regions each input ran, with
counts, from the program's own counters. The worker runs no code of ephyra's: ephyra
starts it in LLVM's continuous mode, where the counters live in a file, and reads that
file before and after each input. Use this for a program that must not share the test's
process (it crashes, leaks, calls `exit`, or is not a library). For C or C++ linked into
the test binary, see [cpp.md](cpp.md). Linux only (the worker driver is).

The example below tests a run-length encoder (`"aaab"` -> `"3a1b"`) whose decoder reads
one digit per run, written in Rust.

## 1. Build the target instrumented

```bash
# Rust
RUSTFLAGS="-C instrument-coverage -C llvm-args=-runtime-counter-relocation" \
    cargo build --release --manifest-path child/Cargo.toml
# C or C++ (clang)
clang -fprofile-instr-generate -fcoverage-mapping -mllvm -runtime-counter-relocation ...
```

`-runtime-counter-relocation` is what makes continuous mode work on Linux. ephyra reads
raw profile versions 10 and 11 (LLVM 19 to 23); `rustc -vV` names the LLVM version.

In the test crate's `Cargo.toml` (the test itself is not instrumented):

```toml
[dev-dependencies]
ephyra = { version = "…", features = ["worker", "coverage"] }
serde_json = "1"
```

## 2. The worker

A `main` that speaks the JSON-lines protocol: one request per line on stdin,
`{"id":1,"seed":...,"deadline_ms":...,"input":...}`, and one reply per line on stdout,
`{"id":1,"output":...}`, echoing the id.

```rust
// child/src/main.rs. The inputs are strings of 'a' and 'b', so there are no escapes
// to parse; a real worker uses a JSON library.
mod rle;

use std::io::{BufRead, Write};

fn main() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("stdin");
        let id = field(&line, "\"id\":", |c| c.is_ascii_digit());
        let input = field(&line, "\"input\":\"", |c| c != '"');
        let output = rle::decode(&rle::encode(input));
        writeln!(out, "{{\"id\":{id},\"output\":\"{output}\"}}").expect("stdout");
        out.flush().expect("stdout");
    }
}

fn field<'a>(line: &'a str, key: &str, keep: impl Fn(char) -> bool) -> &'a str {
    let rest = line.split_once(key).map_or("", |(_, rest)| rest);
    &rest[..rest.find(|c| !keep(c)).unwrap_or(rest.len())]
}
```

Flush after every reply, and exit when stdin closes.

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
    let child = "child/target/release/rle-child";
    let mut worker = Worker::spawn(WorkerSpec::new(child).llvm_coverage(child))
        .unwrap_or_else(|f| f.fail());
    let mut config = Config::default()
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    config.coverage.filter = "rle_child::rle".into();
    let text = gens::string_len(gens::pick_from(vec!['a', 'b']), 0..=30);
    check(&config, text, move |s: String| {
        let out: Value = worker.call(&s).unwrap_or_else(|f| f.fail());
        assert_eq!(out, Value::String(s));
    })
    .assert_passed();
}
```

- `llvm_coverage(binary)` names the instrumented program: the worker itself, or what it
  `exec`s (the process must keep its pid). Its coverage mapping and names are read from
  it. `Worker::spawn` refuses it together with `WorkerSpec::node` or `WorkerSpec::java`,
  whose coverage is V8's or JaCoCo's.
- `config.coverage.filter` selects the functions to track (a crate or module path for
  Rust, a namespace for C++); only their counters are read for each input.
- Run it: `cargo test --test rle`.

## 4. Check attribution

The failing run's report (abridged):

```text
ephyra: FAILED, property panicked: worker exited with code 101 on request 208, after answering 0 requests since it started
  stderr (last 175 of 175 bytes):
    | thread 'main' (12975) panicked at src/rle.rs:21:38:
    | called `Option::unwrap()` on a `None` value
  counterexample: "bbbbbbbbbb"
  coverage source: llvm child (regions)
  missing coverage: 0 inputs
  coverage: 2 of 2 functions in `rle_child::rle` reached, 6 of 6 counters
  worker: 60 spawns, 60 crashes, 0 timeouts
  suspects (239 passing and 41 failing runs over 27 regions):
    1. child/src/rle.rs:2-15 in `rle_child::rle::encode`  ochiai=0.39 delta=0.00  HIGH (both_metrics_rank_1)
    2. child/src/rle.rs:17-25 in `rle_child::rle::decode`  ochiai=0.39 delta=0.00  LOW_MEDIUM (default)
```

- `coverage source: llvm child (regions)`: the child's own counters, by region, with
  counts.
- `missing coverage: 0 inputs`: even the crashing inputs kept their coverage, since the
  counters are in the file.
- `coverage:` names the filter; check it counts the functions you meant.
- `worker: 60 spawns, 60 crashes`: every crash, during the search and while shrinking,
  started a fresh process.
- The child's panic message, from its stderr, is in the failure.

## 5. Traps

- **Do not set `LLVM_PROFILE_FILE` for the child.** ephyra sets it, to a fresh private
  directory under the temporary directory, over any value the environment gives; a
  child that sets its own (`setenv` before `exec`, a wrapper script) writes somewhere
  ephyra does not read.
- **Threads.** Counters are per process: what a background thread runs during a request
  counts as that request's, and what it runs between requests as the run's. A thread
  that keeps running makes every input's coverage noisy; stop it, or run the property
  with `Restart::EveryCase`.
- **Forks share counters** with the parent; a forked child's work is the request's.
- **The main thread must wait in a read of stdin, or a poll.** ephyra reads the counters
  once the process is blocked waiting for its next request, so what it runs after a reply is that
  input's. A program that waits elsewhere (a JVM, a thread parked on a futex) is never
  seen idle, and ephyra stops waiting for it, with a warning.
- **A large binary:** narrow `config.coverage.filter`, so only the selected functions'
  counters are read for each input.
- **LLVM versions.** Another raw profile version than 10 or 11 is refused, with a
  `coverage_source` warning, and every input's coverage is then missing.
- **clang is untried** by ephyra's tests; the Rust path is the one tested.
  Where continuous mode does not work, a fallback is a worker that calls
  `__llvm_profile_write_buffer` after each reply and reports the counters in the generic
  wire format ([API.md](../../API.md), "Coverage from a worker").
- **Whatever the worker prints to stderr is persisted.** Its tail is in every worker
  failure's message, and so in the report's text and JSON, in the `ephyra` command's run
  logs under `.ephyra/` and in any log of the test output.
- **The program, its arguments and its working directory are the property author's.**
  A recipe that takes any of them from generated input is unsafe.
