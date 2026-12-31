# ephyra API reference

A compact inventory of the public API, for people and agents writing
tests. The [library README](crates/ephyra/README.md) explains the ideas; rustdoc
(`cargo doc -p ephyra --open`) has every item. Names not listed here
usually don't exist: see [Things that do not exist](#things-that-do-not-exist).

```rust
use ephyra::prelude::*;           // Gen, GenExt, Source, Config, check, target, assume!, ...
use ephyra::{gens, check_shrinker, Run};
```

## Generators: `Source`, `gens`, `GenExt`

A generator is any `Fn(&mut Source) -> T + Send + Sync`, or a value from
`gens::*`. Every generator owns a shrinker and a mutator.

`Source` (seeded; use no other randomness in a generator):

```rust
g.int(0u32..=9)  g.int(..)  g.index(len)  g.bool()  g.bool_with(0.2)
g.pick(&[a, b])  g.weighted(&[(3, a), (1, b)])  g.f64()  g.f64_bits()
g.size()         g.draw(&other_gen)            g.discard("reason")
```

Constructors in `gens`:

| Constructor | Notes |
|---|---|
| `int(range)` | `i8`..`i64`, `isize`, `u8`..`u64`, `usize`. No `i128`/`u128`: draw an `i64` and widen. |
| `edges(range)` | Only `lo, hi, lo+1, hi-1, 0, 1, -1`; mix with `int` through `frequency`. |
| `bool()`, `bool_with(p)` | |
| `f64()`, `f32()`, `f64_bits()`, `f32_bits()`, `f64_range(a..=b)` | `f64()` is uniform in `[0, 1)` only. `f64_bits()` draws a uniform bit pattern: NaN about 1 in 2,000, infinities and zeros practically never; add them with `frequency` and `constant(f64::INFINITY)`. |
| `char()`, `ascii_char()`, `alphanumeric()` | `char()` is any scalar value, biased to ASCII. |
| `string()`, `string_len(chars, range)` | |
| `vec(elem)`, then `.len(range)` | One element generator. |
| `option(g)`, `result(ok, err)` | |
| `constant(v)`, `pick_from(vec![..])` | |
| `one_of(vec![g.boxed(), ..])`, `frequency(vec![(w, g.boxed()), ..])` | Call `.boxed()` on the result for a `BoxGen`. Combinators, like `map`: no shrinker, and mutation generates afresh (a value does not say which alternative made it). For alternatives that shrink, use an enum with `#[derive(Arbitrary)]` or `dependent` over an index. |
| `recursive(depth, leaf, \|inner\| ..)` | A bounded recursive type. |
| `sized(\|size\| gen)` | Has no shrinker. |
| `dependent(outer, \|a\| inner)` | Returns `(A, B)`. |
| tuples `(g1, g2, g3)`, arrays | Generators too. |
| `ephyra::any::<T>()` | The `Arbitrary` default for std types and derived types. |

**Size.** At iteration `i` the size is `floor(log2(i + 1))`, capped at
`max_size` (100). With the default 100,000 tests it never exceeds 16, so
`vec(x)` and `string()` without an explicit length stay short. Write
`.len(0..=N)` or `string_len(c, 0..=N)` when long inputs matter.

Combinators (`GenExt`):

| Combinator | Keeps shrink and mutate? | For |
|---|---|---|
| `.map(f)` | No: shrinks nothing, mutation regenerates | Cheap reshaping, then `.with_shrink` |
| `.and_then(f)` | No | Rarely; prefer `dependent` |
| `.iso(forward, back)` | Yes, through a bijection | Newtypes and wrappers |
| `.dependent(\|a\| gen_b)` | Yes; returns `(A, B)` | A query over a schema, an index into a length |
| `.filter("why", pred)` | Filters candidates and mutants too; discards after 100 misses (a panic in code that then gets the rejected value counts as the discard) | Rare exclusions; construct valid values instead |
| `.with_shrink(f)` | Adds candidates, tried first | A shrinker on the final type |
| `.with_mutate(f)` | Replaces the mutator | A custom mutator |
| `.collect::<C>()` | Yes | `Vec<(K, V)>` into a map |
| `.boxed()` | Yes | Storing generators, type erasure |

A shrinker on the final type, the usual fix when a report says
`shrinking: 0 of 0 candidates`:

```rust
use std::ops::ControlFlow;
fn shrink_expr(e: &Expr, visit: &mut dyn FnMut(Expr) -> ControlFlow<()>) -> ControlFlow<()> {
    if let Expr::Bin(op, a, b) = e {
        visit((**a).clone())?;               // a child replaces the node
        visit((**b).clone())?;
        shrink_expr(a, &mut |a2| visit(Expr::Bin(*op, Box::new(a2), b.clone())))?;
        shrink_expr(b, &mut |b2| visit(Expr::Bin(*op, a.clone(), Box::new(b2))))?;
    }
    ControlFlow::Continue(())
}
let exprs = expr_gen.with_shrink(shrink_expr);
```

A shrinker makes only strictly smaller candidates, never its input, and
propagates `?`. `#[ephyra::shrinker]` turns an eager `fn(&T) -> Vec<T>` into
one.

Derive:

```rust
#[derive(Clone, Debug, ephyra::Arbitrary)]
enum Op {
    Pop,                                              // the simplest variant first
    Push(#[ephyra(gen = gens::int(0i32..=99))] i32),
    Get(#[ephyra(gen = gens::int(0usize..=9))] usize),
}
// gens::vec(ephyra::any::<Op>()).len(0..=40)
```

Recursive types: `#[ephyra(max_depth = N)]` bounds fields that hold the type
itself (`Box<Self>`, `Vec<Self>`, `Option<Box<Self>>`). A value shrinks to its
children first, then field by field; mutation keeps the bound.

```rust
#[derive(Clone, Debug, ephyra::Arbitrary)]
#[ephyra(max_depth = 4)]
enum Expr { Lit(i8), Add(Box<Expr>, Box<Expr>) }
```

Verifying generators: `check_generator`, `check_shrinker` and `check_mutator`
run through `check`, so they shrink and replay like a property. Mark a
generator and its support predicate with `#[ephyra::generator(pred, metrics
= f)]` and `ephyra check` (the CLI) verifies all of them.

## Properties

A property takes the generated value and returns `()`, `bool`, `TestResult`
or a `Result<_, E: Debug>` of one of these: `Err` is a failure, and `Ok` takes
the verdict of its value (`Ok(false)` fails). Map an `Ok` value that is no
verdict to `()`. A panic anywhere in it, including in the code under test, is
a failure, with its message and location.

- Prefer `()` with `assert!` and `assert_eq!` (which prints both values).
- Use `ephyra::assume!(cond)` to skip inputs that do not apply. The run
  reports `GaveUp` if it exceeds the discard limit or would otherwise pass
  with only discarded inputs.
- Shrinking keeps "the same failure": the same kind and, for a panic, the
  same file and line. Give each check its own `assert!` line so shrinking
  never drifts from one bug to another. An `Err` or `TestResult::fail` from
  two different checks counts as the same failure.
- `ephyra::target(score)` inside a property steers the targeted search
  toward higher scores; `ephyra::cover(cond, label)` checks that a share of
  inputs has a property.
- Not caught: stack overflow, `abort`, segmentation faults, infinite loops,
  out-of-memory. Run code that can do these in a child process with a
  timeout. `Config::timeout_ms` limits the whole run, not one test. Panics
  in an input's own `Debug`, `Clone` or `Drop` and in a sink are not caught
  either.

## Running

The run checks its time limits between inputs. Neither limit can interrupt
a generator or property call.

```rust
let config = Config::default()
    .tests(20_000)                           // passing tests to require
    .seed(7)                                 // a reproducible run
    .budget(Duration::from_secs(600))        // stop the random phase or a search loop early
    .name("decode_never_panics")             // the regressions file's name
    .no_regressions();                       // don't save or replay .ephyra/regressions
let report = check(&config, generator, property);
report.assert_passed();
```

The attribute form gives one `#[test]` per property:

```rust
#[ephyra::test(gen = pairs(), tests = 5000)]        // also: seed = N, max_size = N,
fn decode_inverts_encode(p: Vec<(String, String)>) { // config = expr, search = expr
    assert_eq!(decode(&encode(&p)), Ok(p));
}
```

Environment variables (no recompilation):

| Variable | Effect |
|---|---|
| `EPHYRA_TESTS`, `EPHYRA_SEED`, `EPHYRA_BUDGET_MS`, `EPHYRA_MAX_SIZE` | The budget and the seed |
| `EPHYRA_TIMEOUT_MS` | Set the run timeout in milliseconds |
| `EPHYRA_REPLAY=seed:iteration` | Test that one input first; the report prints the line |
| `EPHYRA_FAILURES=N` | Collect up to N distinct failures instead of stopping at the first |
| `EPHYRA_SHRINK=0` | Report the original failing input |
| `EPHYRA_REGRESSIONS=0` | Don't save or replay remembered failures |
| `EPHYRA_REPORT_JSON=path` | Append each report as a JSON line |
| `EPHYRA_COVERAGE_HTML=dir` | Write the coverage grid page (instrumented builds) |

With the default `json` feature, the runner saves reproducible failures to `.ephyra/regressions/<name>.jsonl` and replays them before searching. For a mutation, it saves the original draw and the sequence of mutation iterations. If it cannot reconstruct the input, as with a mutation of a fixture, it warns and skips saving it. Set `EPHYRA_REGRESSIONS=0` to disable saving and replay.

By default, calls to `check` in the same test share a property name. An input from one generator can look stale to another. Give each property a distinct `Config::name`. Keep the original name for the property that saved the input so it can still replay it.

## Many failures in one run

By default a run stops at the first failure. To collect several distinct
bugs from one long search:

```rust
let config = Config::default().failures(10);          // or EPHYRA_FAILURES=10
#[ephyra::test(gen = cases(), failures = 10)]         // the attribute form
```

The run goes on until it has `n` distinct failures, or its tests or time run
out; failing inputs count as tests, as passing ones do. Each new failure is
shrunk while keeping its signature and reported with its own `reproduce:`
line. Failures with a replay point that reproduce when rerun are
remembered as regressions. Repeats are only counted. `report.failures`
lists them all (`signature`, `count`, `failure`); `report.failure` is still
the first.

A failure's signature, first match wins:

1. `ephyra::signature("display not reparsable: SHOW")` called inside the
   property for that case;
2. `Config::signature(|f: &FailureInfo| ...)` (`f.kind`, `f.message`,
   `f.location`, `f.value`);
3. the default: the panic location `file:line:col`, `returned false`, or the
   `Err` message with numbers and quoted values blanked.

Give each kind of check its own `assert!` line, or name it with
`signature()`, so different bugs don't merge. Manual `Run` loops keep going
past failures too (`while run.wants_more()`); only the first failure is
localized when coverage is on.

## Reading a report

```text
ephyra: FAILED, property panicked: assertion `left == right` failed: step 4: Get(1)
  left: Some(0)
 right: Some(1)
  at tests/model.rs:36:31
  counterexample: (2, [Push(0), Push(0), Pop, Push(1), Get(1)])
  original:       (2, [Get(8), Push(59), ... 32 ops]) (size 0, iteration 0)
  shrinking: 13 of 179 candidates accepted in 0.6 ms
  reproduce: EPHYRA_REPLAY=5713660488102024575:0
```

In code: `report.status` (`Passed`, `Failed`, `GaveUp`, `TimedOut`,
`Aborted`), `report.passed()`, `report.counterexample()`, `report.failure`
(`kind`, `message`, `location`, `original`, `shrunk`, `replay`, `seed`, `flaky`),
`report.tests`, `report.iterations`, `report.discarded`, `report.labels`,
`report.health`, `report.to_json()`.

A passing `#[ephyra::test]` prints the full report to standard output. Use `cargo test -- --show-output` or `cargo test -- --nocapture` to see it.

Both `#[ephyra::test]` and `report.assert_passed()` write selected warnings directly to standard error, even when the Rust test harness hides the report. These include ignored settings, stale regressions, unmet `cover` conditions, and replay points that did not reproduce a failure. Identical warnings about shared settings, coverage, or output appear once per process. To see the full report from `check`, print it yourself.

Health warnings worth acting on (`report.health[i].kind`):

| Kind | Meaning |
|---|---|
| `flaky` | The failure didn't reproduce on a rerun, so it wasn't shrunk: look for state, time or threads |
| `replay` | The run ended before it tested the replay point. |
| `regressions` | The run skipped stored inputs, or could not save a failure or replay a stored input reliably. Check the warning for the cause. |
| `shrink_budget` | Shrinking stopped early; raise `config.shrink.max_steps` |
| `shrinker_panicked` | The shrinker panicked, so a smaller counterexample may exist; `check_shrinker` finds the panic |
| `signature_panicked`, `mutator_panicked` | `Config::signature`, or the mutator during localization, panicked; the report goes on without it |
| `cover` | A `cover(cond, label)` share was below 5% |
| `coverage_plateau` | Coverage stopped growing: the generator is too narrow |
| `coverage_missing`, `coverage_source` | A coverage source lost some inputs' coverage, or had a problem of its own (its model changed, its table filled) |
| `slow_generation` | Generation dominates the time |
| `config_env` | An `EPHYRA_*` variable has a bad value |
| `replay_discarded` | The generator or the property discarded the `EPHYRA_REPLAY` input, so the replay tested nothing |
| `search_error` | A custom search returned `Err`. An otherwise passing run is `Aborted`. |

## Your own loop: `Run`

`check` uses this loop for random testing. If the run can continue and has seeds to mutate, `check` runs a targeted phase before `finish`.

```rust
let mut run = Run::new(&config, generator, property);
// The first `wants_more` replays EPHYRA_REPLAY and the saved regressions.
while run.wants_more() {                    // tests, budget, discards, a failure
    let Some(input) = run.draw() else { continue };
    let tested = run.test(&input);          // .passed() .failed() .novelty() .score()
    if tested.passed() { run.keep(input.value, &tested); }
}
let report = run.finish();                  // shrinks, localizes, saves, reports
```

A failing replay point always stops the search. Distinct failures from stored regressions count toward `Config::failures`. Check the report from `run.finish()` even if the loop body never ran.

If your loop uses neither `wants_more` nor a built-in search loop, call `run.remembered()` before searching. If it returns `true`, stop and call `run.finish()`.

Other steps include `run.mutate(&parent)`, `run.pool_pick()`, `run.keep_always(value, score)`, `run.failure()`, `run.shrink()`, `run.reproduces(&candidate)`, `run.shrunk_to(minimal)`, `run.report()` and, with coverage, `run.suspects()`. See the [complete example](crates/ephyra/examples/custom_loop.rs).

A loop that alternates fresh draws with mutants of inputs that reached new
code, through the run's own pool:

```rust
let mut mutate = false;
while run.wants_more() {
    mutate = !mutate;
    let parent = if mutate { run.pool_pick() } else { None };
    let input = match &parent { Some(p) => run.mutate(p), None => run.draw() };
    let Some(input) = input else { continue };
    let tested = run.test(&input);
    if tested.failed() { break; }
    if tested.novelty() > 0 { run.keep_always(input.value, f64::from(tested.novelty())); }
}
```

The [built-in search loops](crates/ephyra/examples/shipped_loops.rs) in `ephyra::loops` take `(&mut run, &mut pool, fuel)`. `fuzz` keeps inputs that reach new coverage and uses random testing without coverage. `target` ranks seeds by `target(score)`. `perf_fuzz` searches for slow inputs.

The first iteration replays remembered inputs. `fuel` counts only draws and mutations. These loops ignore `Config::tests` and the discard limit but honor the time budget and timeout. With the `coverage` feature, you can use `localize(&mut run, fuel, patience)` to analyze a failure. Call `run.finish()` to get the report.

`fuzz`, `target` and `perf_fuzz` check both limits before each iteration
and the timeout again when fuel runs out. If both limits expire, the
timeout takes priority. After a failure, `localize` and `causality`
use their own limits.

Pools: `Fifo::new()`, `Fifo::with_energy(n)`, `Heap::new()`, `Filo`,
`Singleton::new(policy)`, `DoubleQueue::new()`. Each seed gets 100 mutations
by default, after which `fuzz` degrades to fresh draws; seed the pool with
the project's own inputs and raise the energy:

```rust
use ephyra::loops::{self, SeedPool, Validity};
let mut pool = loops::Fifo::with_energy(20_000);
pool.invest(fixture, Validity { valid: true, score: 1.0 });
loops::fuzz(&mut run, &mut pool, 200_000);
```

## Coverage (in-process, no LLVM tools)

1. `features = ["coverage"]` on the ephyra dependency.
2. `-C instrument-coverage` for the whole build, for example in the test
   crate's `.cargo/config.toml`:

   ```toml
   [build]
   rustflags = ["-C", "instrument-coverage"]
   [env]
   LLVM_PROFILE_FILE = { value = "target/profraw/%m_%p.profraw", relative = true }
   ```

   With `cargo test`, include the flag in the [source of rustflags that Cargo uses](https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags). For example, an exported `RUSTFLAGS` overrides `build.rustflags`, and `CARGO_ENCODED_RUSTFLAGS` overrides both. The `ephyra` CLI adds the flag by default. Point `LLVM_PROFILE_FILE` away from the code under test to keep build scripts from leaving `default_*.profraw` files in the source directories.
3. Say which crate to track when the code under test is another crate
   (a separate test crate): `config.coverage.filter = "mycrate".into();` or
   `EPHYRA_COVERAGE_FILTER=mycrate`. Use the crate name with underscores, or
   a module path (`mycrate::parser`); it covers the crate's methods too, so
   don't copy the `<...>` of demangled method names. `#[ephyra::test]`
   defaults to the test crate's own name, which is right for tests inside
   the project and wrong for a separate test crate. Run
   `cargo test -- --show-output` and check that the `coverage:` line
   names the crate under test.

Run with one test thread (`RUST_TEST_THREADS=1`): counters are
process-global. For a file and line view, set `EPHYRA_COVERAGE_HTML=dir` (or
use `ephyra test`, which writes `.ephyra/coverage/<property>.html`). The
report shows ``coverage: 3 of 5 functions in `tlv` reached`` and lists
unreached and partly covered functions in `report.coverage`.

Uncalled functions count as never reached if the test binary includes their coverage mappings. For integration tests, the linker can omit mappings even in modules the tests use. To retain more mappings, put properties in the crate under test or set `codegen-units = 1` in the active Cargo profile.

To guide the search toward unreached code, add a target with
`config.coverage.targets.push(ephyra::config::CoverageTarget::new("src/parser.rs", 120..=140))`,
or one JSON line per target in `.ephyra/targets.jsonl`. Fault localization
runs on a failure with coverage on and adds `suspects` to the report
(`report.locate`).

## Worker processes (feature `worker`, Linux)

One page per language, from build to traps: [docs/recipes/](docs/recipes) (C/C++
linked in, an LLVM-instrumented child, Python, Node, Java).

`ephyra::worker` drives a program in another language as a long-lived worker
that reads one JSON request per line on stdin and writes one reply per line
on stdout: `{"id":1,"seed":...,"deadline_ms":...,"input":...}` in,
`{"id":1,"output":...}` out.

| Item | Does |
|---|---|
| `Worker::spawn(WorkerSpec::new("python3").args(["worker.py"]))` | Starts it, in its own process group |
| `worker.call(&input)` / `call_line(json)` | One request; `Err(WorkerFailure)` on a crash, timeout, protocol error or failed start |
| `failure.fail()` | Fails the property, with a signature per kind and common signal |
| `WorkerSpec::env(Env::clear().pass([..]).set(k, v))` | The environment: cleared by default, plus `PATH` |
| `.timeout`, `.startup_timeout`, `.grace`, `.stderr_tail`, `.max_message`, `.state_dir` | Limits and where live workers are recorded |
| `.restart(Restart::AfterWorkerFailure / EveryN(n) / EveryCase)`, `worker.recycle()` | When a fresh worker is started |
| `worker.warnings()`, `worker.stats()`, `worker.leftovers()` | What was not blamed on an input (deaths or stray output between requests, a failure a fresh worker did not repeat), counts, workers an earlier run left |
| `worker::seed_of(&input)` | The request's `seed`: FNV-1a over the canonical JSON |

### Coverage from a worker (features `worker` and `coverage-model`)

```rust,ignore
let mut worker = Worker::spawn(WorkerSpec::new("python3").args(["worker.py"]).source_roots(["src"]))?;
let config = Config::default()
    .coverage_source(worker.coverage_source()) // the lines each request ran
    .observer(worker.observer());               // `worker: S spawns, C crashes, T timeouts`
let report = check(&config, my_gen(), move |x| { let _: Value = worker.call(&x).unwrap_or_else(|f| f.fail()); });
```

The worker reports coverage in the reply's `ephyra` key (format: `ephyra::coverage::wire`):
`{"id":1,"output":...,"ephyra":{"cov":{"files":[..],"t":[[file,"mod::fn",[lines]]],"h":[[counter,count]]},"at":{"file":..,"line":..}}}`.
`ephyra worker-shim python` writes `ephyra_worker.py`, which does this for Python 3.12+
(`ephyra_worker.serve(handle, targets=[mymodule])`). The report gains `coverage source:` and
`missing coverage:` lines; targets, guided search, fault localization and the grid work as
in-process. The grid shows a file's text only below `source_roots`. Any other source:
implement `ephyra::coverage::CoverageSource` and pass it to `Config::coverage_source`.

A C, C++ or Rust worker built with LLVM coverage needs no code of ephyra's (feature
`coverage` too): `WorkerSpec::new("./child").llvm_coverage("./child")` runs it in
continuous mode and reads its own counters per input (`coverage source: llvm child
(regions)`, with counts). Build it with `-C instrument-coverage -C
llvm-args=-runtime-counter-relocation` (rustc) or `-fprofile-instr-generate
-fcoverage-mapping -mllvm -runtime-counter-relocation` (clang). Raw profile versions 10
and 11 (LLVM 19 to 23) are read; another is refused with a `coverage_source` warning.

`WorkerSpec::node("harness.js")` drives a Node module (CommonJS or ESM) whose exported
function (`module.exports`, `default` or `handle`) takes each input; a throw becomes the
output `{"exception","message"}`. Its `coverage_source()` reports each request's lines
with block counts (`coverage source: node (block counts)`), from V8's precise coverage
taken over the DevTools protocol through the worker's stdio: no port is opened. Covered:
`file:` scripts outside `node_modules`, functions named by their path below the worker's
working directory; what runs outside a request (a module body at load, a timer between
requests) is no input's. The worker refuses to start when the inspector listens on a port.

A JVM under the JaCoCo agent (jars supplied by the user): `ephyra worker-shim java` writes
`EphyraWorker.java` and `MapGen.java`; compile them onto the classpath (`MapGen` with JaCoCo
core and ASM), and spawn

```rust,ignore
let java = Java::new("com.example.Harness", "jacoco/jacocoagent.jar", "com.example.*")
    .classpath(["target/classes", "glue"]).tools([/* org.jacoco.core and asm jars */]).sources(["src/main/java"]);
let mut worker = Worker::spawn(WorkerSpec::java(java))?; // Harness: public static String handle(String json)
```

`MapGen` checks the handler and builds the probe -> line table once at spawn
(`Java::table_timeout`, default 5 minutes); each reply carries the agent's execution data,
which ephyra parses (`coverage source: jacoco (probes), no counts`). The agent runs with
`output=none`, so what ephyra starts opens no port; `JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`,
`_JAVA_OPTIONS`, `OPENJ9_JAVA_OPTIONS` and `IBM_JAVA_OPTIONS` reach the JVM only when
`Env::set` sets them (`Java::jvm_args` are the caller's, unchecked).

## The `ephyra` command

`cargo install ephyra-cli`.

| Command | Does |
|---|---|
| `ephyra guide` | Prints the guide to writing generators and strategies that pass `check` |
| `ephyra check` | Verifies every `#[ephyra::generator]` and every strategy of a property that can discard: values satisfy the predicate, shrink candidates and mutants stay valid, shrink chains settle, metrics are finite. Exit 0 passed, 1 failed, 2 work left. `--list` shows what it found. |
| `ephyra test` | Runs the suite with artifacts in `.ephyra/` |
| `ephyra visualize` | A local page for exploring and rerunning runs |
| `ephyra worker-shim python [--out DIR] [--force]` | Writes `ephyra_worker.py`, the Python worker with line coverage |
| `ephyra worker-shim java [--out DIR] [--force]` | Writes `EphyraWorker.java` and `MapGen.java`, the JVM worker under JaCoCo |

The CLI instruments builds by default; pass `--no-instrument`, or set
`LLVM_PROFILE_FILE`, if that gets in the way.

## Things that do not exist

- `gens::vec_of`, `gens::vec_of_len`, `gens::tuple_vec`, `gens::bool_`.
- Integer generators for `i128` or `u128`.
- A per-test timeout for an in-process property (a worker call has one:
  `WorkerSpec::timeout`).
- A public `Report::new`.
- A server mode for the worker driver: `ephyra::worker` drives a program that
  reads requests on stdin, not one that listens on a port or daemonises.
- `ephyra::worker` on macOS or Windows, and so a Windows process-tree kill.
- Automatic seeding from files: read them and `pool.invest(...)` them.
