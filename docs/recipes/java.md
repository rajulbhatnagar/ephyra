# Java

A property can drive Java code that runs in a JVM worker, through `ephyra::worker`,
and read which lines each input ran from the JaCoCo agent. The worker is
`EphyraWorker`, and the probe -> line table is built once per spawn by `MapGen`; both are
written out by `ephyra worker-shim java`. The JaCoCo jars are yours to supply (EPL-2.0;
ephyra ships none). Linux only (the worker driver is); tested with JDK 17 and JaCoCo
0.8.12.

The example below tests a run-length encoder (`"aaab"` -> `"3a1b"`) whose decoder reads
one digit per run.

## 1. Build the target instrumented

The agent instruments the classes as the JVM loads them: compile them as usual. Get, in
a directory of their own (here `jacoco/`), the agent and what `MapGen` needs, from Maven
Central, and check their `.sha1` files:

```text
org.jacoco.agent-0.8.12-runtime.jar   (or jacocoagent.jar from JaCoCo's release zip)
org.jacoco.core-0.8.12.jar
asm-9.7.jar  asm-commons-9.7.jar  asm-tree-9.7.jar
```

In the test crate's `Cargo.toml`:

```toml
[dev-dependencies]
ephyra = { version = "…", features = ["worker", "coverage-model"] }
serde_json = "1"
```

## 2. The worker

```text
src/demo/Rle.java       the code under test
src/demo/Harness.java   the handler
glue/                   EphyraWorker and MapGen
tests/rle.rs            the property
```

The handler is a public class with `public static String handle(String json)`: it gets
the request's input as JSON text and returns the output's. The JDK has no JSON parser;
use the project's own (Jackson, Gson) for anything but the simplest inputs.

```java
// src/demo/Harness.java
package demo;

public class Harness {
    // The inputs here are strings of 'a' and 'b', so the quotes are all there is to
    // parse; a real harness uses a JSON library.
    public static String handle(String json) {
        String s = json.substring(1, json.length() - 1);
        return "\"" + Rle.decode(Rle.encode(s)) + "\"";
    }
}
```

Write out the glue and compile everything, `MapGen` against JaCoCo core and ASM:

```bash
ephyra worker-shim java --out glue
javac -d classes src/demo/Rle.java src/demo/Harness.java
javac -d glue glue/EphyraWorker.java
javac -cp jacoco/org.jacoco.core-0.8.12.jar:jacoco/asm-9.7.jar:jacoco/asm-commons-9.7.jar:jacoco/asm-tree-9.7.jar \
    -d glue glue/MapGen.java
```

- A throwable from `handle` becomes the output `{"exception": "<class>", "message":
  "<text>"}` of its root cause (the innermost cause, at most 16 deep), and the innermost
  frame of that cause in a covered class is where the input failed, for fault
  localization.
- What the handler prints goes to stderr.
- The handler's class is loaded uninitialized: its static initializer runs in the first
  request, and if it fails, that is every request's exception.

## 3. The property

```rust
// tests/rle.rs
use ephyra::{
    check, gens,
    worker::{Java, Worker, WorkerSpec},
    Config,
};
use serde_json::Value;

#[test]
fn rle_round_trips() {
    let java = Java::new("demo.Harness", "jacoco/org.jacoco.agent-0.8.12-runtime.jar", "demo.*")
        .classpath(["classes", "glue"])
        .tools([
            "jacoco/org.jacoco.core-0.8.12.jar",
            "jacoco/asm-9.7.jar",
            "jacoco/asm-commons-9.7.jar",
            "jacoco/asm-tree-9.7.jar",
        ])
        .sources(["src"]);
    let mut worker = Worker::spawn(WorkerSpec::java(java)).unwrap_or_else(|f| f.fail());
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

- `Java::new(handler, agent, includes)`: `includes` is JaCoCo's syntax, class names with
  `*` and `?`, several joined by `:`.
- `.sources` names the source directories: files are named below them, and they are the
  grid's source roots, so the grid shows their text.
- `Worker::spawn` runs `MapGen` first. It checks the handler's class and signature and
  the classpath, so a wrong setup fails the spawn, not the first input.
- Run it: `cargo test --test rle`.

## 4. Check attribution

The failing run's report (abridged):

```text
ephyra: FAILED, property panicked: assertion `left == right` failed
  left: Object {"exception": String("java.lang.StringIndexOutOfBoundsException"), "message": String("String index out of range: 3")}
 right: String("bbbbbbbbbb")
  counterexample: "bbbbbbbbbb"
  coverage source: jacoco (probes), no counts
  missing coverage: 0 inputs
  coverage: 3 of 5 functions reached, 15 of 17 counters
  never reached: demo::Harness::<init>, demo::Rle::<init>
  worker: 0 spawns, 0 crashes, 0 timeouts
  suspects (72 passing and 46 failing runs over 15 regions):
    1. src/demo/Rle.java:17-22 in `demo::Rle::decode`  ochiai=0.62 delta=0.00  HIGH panic-site (singleton_panic_overlap)
    2. src/demo/Harness.java:9-10 in `demo::Harness::handle`  ochiai=0.62 delta=0.00  LOW_MEDIUM (default)
    3. src/demo/Rle.java:6-13 in `demo::Rle::encode`  ochiai=0.62 delta=0.00  LOW_MEDIUM (default)
```

- `coverage source: jacoco (probes), no counts`: by line, the lines of the probes each
  request set, as JaCoCo's Analyzer places them.
- `missing coverage: 0 inputs`: every request's execution data arrived and matched the
  table.
- `never reached` lists the implicit constructors (`<init>`) of the two classes, which
  nothing calls: the table has every method of the included classes.
- The report's health notes classes that ran but are not in the table, and classes or
  classpath entries `MapGen` could not read.

## 5. Traps

- **No port.** The agent runs with `output=none`. `JAVA_TOOL_OPTIONS`,
  `JDK_JAVA_OPTIONS`, `_JAVA_OPTIONS`, `OPENJ9_JAVA_OPTIONS` and `IBM_JAVA_OPTIONS` reach
  the JVM only when `Env::set` sets them, since they could load a debugger agent that
  listens. `Java::jvm_args` are yours and are not checked, and reach `MapGen` too: never
  put `-agentlib:jdwp` there (a debugger would attach to `MapGen` first, and with
  `suspend=y` hold the spawn until `table_timeout`).
- **The class bytes must match.** A class is known by the CRC64 of its class file:
  `MapGen` must read the same class files the agent instruments (the classpath's), and
  run with the agent's JaCoCo version. A request under another version is missing.
- **`MapGen`'s classpath** needs JaCoCo core and ASM (`.tools`); the worker's does not.
- **`MapGen` takes time:** one Analyzer pass per probe, about 6 s for 4,600 probes, at
  every spawn. Narrow the includes, or raise `Java::table_timeout` (default 5 minutes).
- **A crash loses its request's coverage.** `Runtime.halt`, a JVM abort or a kill leaves
  no reply, so that input is counted in `missing coverage`.
- **A JVM costs about 130 to 160 ms to start** (`MapGen` runs only at `Worker::spawn`,
  not at a restart): shrinking a crash, which restarts the worker for every candidate,
  is slow. `Restart::EveryCase` is slower still.
- **Whatever the worker prints to stderr is persisted.** Its tail is in every worker
  failure's message, and so in the report's text and JSON, in the `ephyra` command's run
  logs under `.ephyra/` and in any log of the test output.
- **The program, its arguments and its working directory are the property author's.**
  A recipe that takes any of them from generated input is unsafe.
- **Deserialize the output into `serde_json::Value`** (or a type that also accepts the
  exception object). An output that does not deserialize into the type asked for (a
  `String` when `handle` threw) is a protocol error: the worker is killed, and each
  failing input then costs a JVM start, shown as spawns on the report's `worker:` line.
- **Threads.** Lines that other threads run during a request count as its own.
