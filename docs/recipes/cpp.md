# C and C++ linked into the test binary

A Rust test that calls C or C++ code built into the same binary (a `-sys`
crate, or a library the `cc` crate compiles) can have ephyra read that code's
coverage in-process, the way it reads Rust's. clang instruments the C/C++
objects, clang's profile runtime is linked in, and the `coverage-force`
feature tells ephyra the counters are there. Rust itself can stay
uninstrumented, so the counters are the C/C++ code's alone. For a C or C++
program that runs as a process of its own, see [llvm-child.md](llvm-child.md).

The working examples are [`case-studies/sqlite/coverage`](../../case-studies/sqlite/coverage)
(C, Linux and macOS) and [`case-studies/ada/coverage`](../../case-studies/ada/coverage)
(C++, macOS).

## 1. Build the target instrumented

In the test crate's `.cargo/config.toml` (Linux):

```toml
[env]
CC = "clang"
CXX = "clang++"
CFLAGS = "-fprofile-instr-generate -fcoverage-mapping"
CXXFLAGS = "-fprofile-instr-generate -fcoverage-mapping"
LLVM_PROFILE_FILE = { value = "target/profraw/%m_%p.profraw", relative = true }

# Rust links with -nodefaultlibs and clang puts its profile runtime after -lc,
# so the runtime's reference to atexit is left unresolved unless the linker is
# told up front that atexit is needed.
[target.x86_64-unknown-linux-gnu]       # likewise aarch64-unknown-linux-gnu
linker = "clang"
rustflags = ["-C", "link-arg=-fprofile-instr-generate", "-C", "link-arg=-Wl,-u,atexit"]
```

On macOS, link clang's profile runtime by path, as the ada case study does
(`clang --print-runtime-dir` gives the directory):

```toml
[target.aarch64-apple-darwin]           # likewise x86_64-apple-darwin
rustflags = ["-C", "link-arg=<clang runtime dir>/libclang_rt.profile_osx.a"]
```

And in `Cargo.toml`:

```toml
[dependencies]
ephyra = { version = "…", features = ["coverage-force"] }
```

The build script cannot see C/C++ instrumentation, so `coverage-force` is the
switch: it makes the build link against the profile runtime, which must then
be there.

## 2. The worker

None: the code runs in the test process.

## 3. The property

An ordinary property, with the coverage filter pointed at the C/C++ code. C++
functions read demangled, so a namespace works as a filter. C functions have
no namespace for a filter to name: track them with coverage targets (a file
and line range adds the functions there to the tracked set), or read the
counters directly with `ephyra::coverage::Functions` and `snapshot`, as the
SQLite case study does.

```rust
// `urls()` is the generator, `ada` the crate's bindings to the C++ library.
#[test]
fn parses_what_it_prints() {
    let mut config = ephyra::Config::default();
    config.coverage.filter = "ada".into(); // a C++ namespace
    ephyra::check(&config, urls(), |url| {
        let parsed = ada::parse(&url);
        parsed.is_err() || ada::parse(&parsed.unwrap().href()).is_ok()
    })
    .assert_passed();
}
```

Run it on one test thread, for exact attribution:
`cargo test -- --test-threads=1`.

## 4. Check attribution

The report's `coverage:` line names the filter and counts its functions, one
per function the profile records (copies of one function compiled into
several objects count once). A constructor's or destructor's variants (`C1`,
`C2`, `D0`, ...) are separate functions; when several are recorded, each
shows its variant (`Foo::Foo() [C1]`). A function with internal linkage keeps its file
(`ada.cpp: ada::helpers::trim()`). If the line says no functions matched,
the counters were not found: see the traps.

## 5. Traps

- **Where the config goes.** Cargo reads `.cargo/config.toml` from the
  current directory up. Run from the test crate's directory, or put the
  config at the workspace root.
- **Feature unification.** `coverage-force` on one crate turns ephyra's
  instrumented mode on for every binary in the build that links ephyra; a
  binary without the profile runtime then fails to link. Keep the C/C++
  coverage tests in a crate of their own, outside the workspace or built
  alone, as `case-studies/sqlite/coverage` does.
- **Doctests.** Doctests get neither `RUSTFLAGS` nor config rustflags, but
  with `coverage-force` they link ephyra's instrumented mode, so they fail to
  link. Give them the link arguments in `RUSTDOCFLAGS`
  (`RUSTDOCFLAGS="-C link-arg=-fprofile-instr-generate -C link-arg=-Wl,-u,atexit"`),
  or run `cargo test --tests`.
- **`CFLAGS` instruments everything.** `[env]` `CFLAGS` and `CXXFLAGS`
  reach every C/C++ build in the graph, unrelated `-sys` crates included. To
  instrument only the target library, add the flags in its `build.rs`
  instead: `cc::Build::new().flag("-fprofile-instr-generate").flag("-fcoverage-mapping")`.
- **LLVM versions.** With Rust uninstrumented only clang's profile runtime is
  linked, and ephyra reads clang's raw format. Instrumenting Rust too
  (`-C instrument-coverage`) links rustc's runtime as well: clang's LLVM major
  version must then match rustc's (`rustc -vV`, `clang --version`), or the
  records do not parse and no functions are found. Apple clang numbers its
  versions differently from LLVM.
- **`ephyra test`, `check` and `visualize`** add `-C instrument-coverage`
  to the rustc flags Cargo would use, config rustflags included, so the
  config's link arguments still apply; with instrumented Rust, mind the LLVM
  versions above. Pass `--no-instrument` to leave the flags as they are. To
  give the link arguments on the command line instead, use
  `--rustflags "-C link-arg=-fprofile-instr-generate -C link-arg=-Wl,-u,atexit"`;
  they are added after Cargo's flags. When Cargo's flags cannot be resolved
  (see the CLI's README), the CLI warns and adds neither.
- **One test thread.** Counters are process-wide; other test threads running
  the same C/C++ code pollute a case's coverage.

This page was written from the two case studies' configurations; the Linux
C++ path (`CXX = "clang++"`) has not been run end to end on a host with clang.
