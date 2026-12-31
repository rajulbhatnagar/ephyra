# Recipes: testing code in other languages

One page per kind of target. Each has the same five parts: build the target
instrumented, the worker, the property, checking attribution (the report's
`coverage source:` and `missing coverage:` lines), and the traps. The worker
pages' example is a run-length encoder with the same bug, and the report quoted is
one the example printed.

| Code under test | Page | Worker | Coverage source |
|---|---|---|---|
| C or C++ linked into the test binary | [cpp.md](cpp.md) | none | in-process |
| A C, C++ or Rust program built with LLVM coverage | [llvm-child.md](llvm-child.md) | your `main` | `llvm child (regions)` |
| Python 3.12 or later | [python.md](python.md) | `ephyra worker-shim python` | `python (lines)` |
| Node.js | [node.md](node.md) | built in (`WorkerSpec::node`) | `node (block counts)` |
| Java | [java.md](java.md) | `ephyra worker-shim java` | `jacoco (probes)` |

Anything else gets the worker driver, without coverage, from a worker that
follows the protocol in [API.md](../../API.md) ("Worker processes"), and coverage
if the worker reports its own in the wire format ("Coverage from a worker").
