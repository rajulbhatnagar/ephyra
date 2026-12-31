# Regressions: fixed bugs, re-injected

Every bug fixed in Ephyra comes with a property that catches its **class**, not only the
case that was reported. Each bug also gets an entry here that proves the property catches
it: the fix, reversed, as a patch. The layout follows
[etna-workloads](https://github.com/datadog-labs/etna-workloads), adapted to a code base
that changes every day instead of a pinned release. The method is described in
[CONTRIBUTING.md](../CONTRIBUTING.md#bugs-a-property-for-the-class-and-a-regression-entry).

```
python3 regressions/run.py               # fix soundness, then bug soundness, for every entry
python3 regressions/run.py ID ...        # only some entries
python3 regressions/run.py --matrix      # every oracle against every injection
python3 regressions/run.py --check       # only check that every injection applies and reverses
```

The runner copies the library to a scratch directory, so your working tree is never
touched and uncommitted changes are tested as they are. It builds in
`target/regressions`. CI runs it on every pull request, and nightly with `--matrix`
([`.github/workflows/regressions.yml`](../.github/workflows/regressions.yml)).

## What it checks

- **The injection is exact.** `injection.patch` applies to the current tree and reverses
  back to it byte for byte. It touches implementation files only.
- **Fix soundness.** On the clean tree every oracle and regression test passes.
- **Bug soundness.** With the injection applied, every oracle fails under its fixed seed.
  An oracle that passes on its injection is too weak for its class.

## The entries

| entry | bug | class | reported by | fixed by |
|---|---|---|---|---|
| [`f32-rounds-up-to-one`](f32-rounds-up-to-one) | #40 | generator-domain | Doğaç Eldenk | Yusuf Eren Bozkurt (#137) |
| [`f64-range-width-overflow`](f64-range-width-overflow) | #41 | generator-spread | Doğaç Eldenk | Bruno Volpato (#69) |
| [`dependent-shrink-ignores-discard`](dependent-shrink-ignores-discard) | #44 | shrink-support | Doğaç Eldenk | |
| [`f32-bits-infinity-shrinks-to-itself`](f32-bits-infinity-shrinks-to-itself) | #47 | shrink-progress | Doğaç Eldenk | |
| [`any-float-shrink-cycle`](any-float-shrink-cycle) | | shrink-termination | ephyra-agent | ephyra-agent |
| [`vec-len-accepts-empty-range`](vec-len-accepts-empty-range) | #94 | generator-domain | David R. MacIver | Daniele |
| [`names-sharing-a-file-replay-each-other`](names-sharing-a-file-replay-each-other) | #48 | replay-isolation | Doğaç Eldenk | Yusuf Eren Bozkurt (#136) |
| [`hash-collection-replays-stale`](hash-collection-replays-stale) | #46 | replay-fidelity | Doğaç Eldenk | Bruno Volpato (#73) |
| [`replay-mixes-map-entries`](replay-mixes-map-entries) | | replay-fidelity | Bruno Volpato | Bruno Volpato (#73) |
| [`discarded-regression-counts-as-replayed`](discarded-regression-counts-as-replayed) | | replay-fidelity | (review of #146) | |
| [`save-glues-onto-a-line-without-newline`](save-glues-onto-a-line-without-newline) | #59 | replay-durability | Doğaç Eldenk | |
| [`a-bad-line-drops-the-file`](a-bad-line-drops-the-file) | #59 | replay-durability | Doğaç Eldenk | |
| [`mutation-failure-not-saved`](mutation-failure-not-saved) | | replay-fidelity | Bruno Volpato | Bruno Volpato (#74) |
| [`loops-skip-remembered-inputs`](loops-skip-remembered-inputs) | | replay-fidelity | Bruno Volpato | Bruno Volpato (#68) |
| [`result-ok-value-ignored`](result-ok-value-ignored) | | verdict-return-value | (described in #63) | Bruno Volpato (#63) |
| [`run-of-discards-passes`](run-of-discards-passes) | | verdict-evidence | (described in #65) | Bruno Volpato (#65) |
| [`panic-after-discard-aborts`](panic-after-discard-aborts) | | verdict-discard | (described in #76) | Bruno Volpato (#76) |
| [`failures-n-never-ends`](failures-n-never-ends) | #42 | verdict-termination | Doğaç Eldenk | Bruno Volpato (#66) |
| [`targeted-phase-ignores-discard-limit`](targeted-phase-ignores-discard-limit) | #102 | verdict-evidence | David R. MacIver | |
| [`coverage-setup-uses-run-time`](coverage-setup-uses-run-time) | | verdict-time | Bruno Volpato | Bruno Volpato (#64) |
| [`search-loops-ignore-time-limits`](search-loops-ignore-time-limits) | | verdict-time | Bruno Volpato | Bruno Volpato (#67) |
| [`targeted-phase-ignores-budget`](targeted-phase-ignores-budget) | | verdict-time | (the default budget) | |
| [`search-error-ignored`](search-error-ignored) | | verdict-return-value | Bruno Volpato | Bruno Volpato (#83) |
| [`a-choice-runs-other-alternatives-hooks`](a-choice-runs-other-alternatives-hooks) | | shrink-support | (described in #70) | |
| [`handled-panic-becomes-the-message`](handled-panic-becomes-the-message) | #58 | report-message | Doğaç Eldenk | |
| [`resumed-payload-message-lost`](resumed-payload-message-lost) | #101 | report-message | David R. MacIver | |
| [`two-panics-on-a-line-are-one-failure`](two-panics-on-a-line-are-one-failure) | #100 | report-failure-kept | David R. MacIver | |
| [`max-depth-fresh-value-at-the-top`](max-depth-fresh-value-at-the-top) | | generator-domain | (injected, #143) | never shipped |
| [`max-depth-option-at-depth-zero`](max-depth-option-at-depth-zero) | | generator-domain | (injected, #143) | never shipped |
| [`max-depth-children-not-candidates`](max-depth-children-not-candidates) | | shrink-progress | (injected, #143) | never shipped |
| [`replay-of-a-generator-panic-passes`](replay-of-a-generator-panic-passes) | #97 | report-replay | David R. MacIver | |
| [`discarded-replay-reports-a-pass`](discarded-replay-reports-a-pass) | | report-replay | Vincent Koc | Vincent Koc (#146) |
| [`replay-reports-a-random-seed`](replay-reports-a-random-seed) | #98 | report-replay | David R. MacIver | |
| [`checker-counterexample-outside-support`](checker-counterexample-outside-support) | #113 | report-counterexample | David R. MacIver | |
| [`shrink-panic-escapes-check`](shrink-panic-escapes-check) | | report-survives | (described in #72) | Bruno Volpato (#72) |
| [`mutator-seeded-by-call-count`](mutator-seeded-by-call-count) | | report-replay | Bruno Volpato | Bruno Volpato (#75) |
| [`mutator-ignores-filter-limit`](mutator-ignores-filter-limit) | #112 | report-counterexample | David R. MacIver | Bruno Volpato (#75) |
| [`feature-histogram`](feature-histogram) | #56 | report-histogram | Doğaç Eldenk | Bruno Volpato (#78) |
| [`feature-mean-outside-range`](feature-mean-outside-range) | | report-histogram | (consolidating #78) | |
| [`config-file-resets-omitted-fields`](config-file-resets-omitted-fields) | #45 | config-precedence | Doğaç Eldenk | Bruno Volpato (#77) |
| [`settings-before-config-ignored`](settings-before-config-ignored) | #55 | config-precedence | Doğaç Eldenk | Bruno Volpato (#81) |
| [`silent-passing-report`](silent-passing-report) | | report-visibility | Bruno Volpato | Bruno Volpato (#82) |
| [`uncalled-functions-not-reported`](uncalled-functions-not-reported) | | coverage-reach | Bruno Volpato | Bruno Volpato (#80) |
| [`windows-counters-misaligned`](windows-counters-misaligned) | | coverage-counts | Bruno Volpato | Bruno Volpato (#79) |
| [`check-ignores-imported-attributes`](check-ignores-imported-attributes) | #125 | cli-index | David R. MacIver | lupodevelop (#155) |
| [`check-misses-extern-crate-aliases`](check-misses-extern-crate-aliases) | | cli-index | (review of #155) | |
| [`check-misses-relative-paths`](check-misses-relative-paths) | | cli-index | (review of #155) | |
| [`check-ignores-glob-imports`](check-ignores-glob-imports) | | cli-index | (review of #155) | |
| [`expansion-test-attribute-captured`](expansion-test-attribute-captured) | | macro-hygiene | (review of #155) | |
| [`visualize-request-values-become-flags`](visualize-request-values-become-flags) | | visualize-run | Bruno Volpato | Bruno Volpato (#84) |
| [`visualize-harness-options-widen-the-filter`](visualize-harness-options-widen-the-filter) | | visualize-run | Bruno Volpato | Bruno Volpato (#84) |
| [`visualize-runs-packages-outside-the-workspace`](visualize-runs-packages-outside-the-workspace) | | visualize-run | Bruno Volpato | Bruno Volpato (#84) |
| [`visualize-answers-any-host`](visualize-answers-any-host) | | visualize-origin | Bruno Volpato | Bruno Volpato (#85) |
| [`visualize-trusts-other-local-ports`](visualize-trusts-other-local-ports) | | visualize-origin | Bruno Volpato | Bruno Volpato (#85) |
| [`visualize-repeated-headers-last-wins`](visualize-repeated-headers-last-wins) | | visualize-origin | Bruno Volpato | Bruno Volpato (#85) |
| [`visualize-pages-can-be-framed`](visualize-pages-can-be-framed) | | visualize-origin | Bruno Volpato | Bruno Volpato (#85) |
| [`visualize-skip-value-taken-as-exact`](visualize-skip-value-taken-as-exact) | | visualize-run | Bruno Volpato | Bruno Volpato (#87) |
| [`check-misses-non-lib-crate-types`](check-misses-non-lib-crate-types) | | cli-run | Bruno Volpato | Bruno Volpato (#86) |
| [`check-cannot-load-shared-libraries`](check-cannot-load-shared-libraries) | | cli-run | Bruno Volpato | Bruno Volpato (#86) |
| [`check-builds-with-harness-arguments`](check-builds-with-harness-arguments) | | cli-run | Bruno Volpato | Bruno Volpato (#87) |
| [`test-ignores-saved-failures`](test-ignores-saved-failures) | | cli-run | Bruno Volpato | Bruno Volpato (#88) |
| [`test-hides-configured-rustflags`](test-hides-configured-rustflags) | | cli-run | Bruno Volpato | Bruno Volpato (#89) |
| [`test-encoded-rustflags-drop-coverage`](test-encoded-rustflags-drop-coverage) | | cli-run | Bruno Volpato | Bruno Volpato (#89) |
| [`cpp-names-stay-mangled`](cpp-names-stay-mangled) | | report-function-names | (multi-language RFC spike) | Rajul Bhatnagar |
| [`unbracketed-coverage-credited-to-a-case`](unbracketed-coverage-credited-to-a-case) | | report-coverage-source | (injected, never shipped) | never shipped |
| [`profraw-v11-rejected`](profraw-v11-rejected) | | report-coverage-source | (injected, never shipped) | never shipped |
| [`visualize-accepts-any-host`](visualize-accepts-any-host) | | server-exposure | Rajul Bhatnagar | Rajul Bhatnagar |
| [`range-spans-mark-whole-lines`](range-spans-mark-whole-lines) | | report-coverage-source | (injected, never shipped; the RFC's s4b spike) | never shipped |

These properties catch the injected bugs.

- [`every_builtin_generator_keeps_its_contract`](../crates/ephyra/tests/gen_contract.rs) catches
  the generator bugs (the first five rows, and `a-choice-runs-other-alternatives-hooks`).
- [`every_builtin_generator_rejects_an_empty_range`](../crates/ephyra/tests/gen_contract.rs)
  catches `vec-len-accepts-empty-range`: every built-in generator that takes a range panics
  on a range with no values.
- [`a_saved_failure_is_replayed_for_its_own_property_only`](../crates/ephyra/tests/replay_contract.rs)
  catches the replay bugs (the next eight), whatever drives the run that replays.
- [`a_runs_verdict_matches_what_its_inputs_did`](../crates/ephyra/tests/verdict_contract.rs)
  catches the verdict bugs (the next nine), including time limits and custom searches.
- [`what_a_report_says_is_true`](../crates/ephyra/tests/report_contract.rs) catches the
  report bugs (the `report-*` rows, except `silent-passing-report`): of a failing report, its
  message, counterexample, replay point and seed, including discarded replays and mutation
  checks that miss failures or cannot reproduce them; of every report, its summary line and
  its feature summaries.
- [`every_derived_recursive_type_keeps_its_contract`](../crates/ephyra/tests/gen_contract_derived.rs) catches the `max_depth` bugs. These bugs were introduced only to test the property and never shipped.
- [`each_setting_uses_the_last_layer_that_names_it`](../crates/ephyra/tests/config_contract.rs) catches `config-file-resets-omitted-fields`: every setting takes the value of the last layer (code, `EPHYRA_CONFIG`, `EPHYRA_*`) that names it.
- [`moving_config_preserves_the_expansion`](../crates/ephyra-macros/src/lib.rs) catches `settings-before-config-ignored`, the same contract for the macro's layer: over every order of the arguments, `#[ephyra::test]` applies its settings over `config` in the order written.
- [`what_coverage_says_is_true`](../crates/ephyra/tests/coverage.rs) catches the `coverage-*`
  rows: each function's counter reads the number of times it ran, and a
  run reports exactly the functions its inputs did not call as never reached, including
  ones without counters. `windows-counters-misaligned` shows only on Windows (`"os":
  "windows"`); the Windows leg of the regressions workflow runs it.
- [`check_finds_every_spelling_of_the_attributes`](../crates/ephyra-cli/src/index.rs) catches
  the `cli-index` rows: over drawn crates whose functions spell the attributes every way Rust
  allows (and decoys that are another crate's), `ephyra check` indexes exactly ephyra's, and
  warns where a glob of another crate leaves it undecided. The expected answers are built
  with the source; rustc's own expansion of 100 drawn crates agreed on all 749 functions.
- [`expansions_name_the_test_attribute_by_its_full_path`](../crates/ephyra-macros/src/lib.rs)
  catches `expansion-test-attribute-captured`: whatever the caller imports, the tests the
  macros emit are the standard library's.
- [`a_run_runs_only_what_it_names`](../crates/ephyra-cli/src/serve.rs) catches the
  `visualize-run` rows: over drawn run requests (names like flags, globs, versions, partial
  test names), `--cargo-args` and workspaces, `ephyra visualize` refuses a name it cannot pass
  as a name, or runs a command that, read as cargo and the test harness read their command
  lines, selects the named package and example or test and has only the user's and the
  server's own options; the test binary's own `--list` then selects exactly the named test.
- [`only_this_server_is_answered`](../crates/ephyra-cli/src/serve.rs) catches the
  `visualize-origin` rows: over drawn `Host` and `Origin` headers (other names, ports and
  schemes, repeated, in any case and order), the server answers exactly the requests for
  itself, refuses the rest with 403 before acting on them, and no answer can be framed.
- [`ephyra_test_and_check_act_as_cargo_builds_and_runs`](../crates/ephyra-cli/tests/agrees_with_cargo.rs)
  catches the `cli-run` rows: over packages (the library's crate types, a sound or broken
  generator, a failure `cargo test` saved) and runs (rustc flags from `.cargo/config.toml`,
  `--config`, `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS`; cargo and harness arguments; run from
  the package or `tests/`, with or without `--dir`), `ephyra test` starts the tests `cargo
  test` starts, with the same results and exit code, and builds with cargo's rustc flags and
  `-C instrument-coverage`; `ephyra check` passes the sound generator and fails the broken
  one. Its domain is a few knobs of a few values, and each case builds real packages, so its
  cases are enumerated rather than drawn: a pairwise covering array (29 cases), in which no
  value hides another knob's effect.
- [`profile_names_read_demangled_and_distinct`](../crates/ephyra/src/coverage/names.rs) catches `cpp-names-stay-mangled`: over generated Itanium, Rust, C, corrupt and pathological profile names (and the host's libstdc++ symbols, when there is one), names never panic, C++ reads demangled with its file kept, a symbol no demangler accepts comes back unchanged, and distinct functions read distinctly.
- [`passing_output_follows_harness_flags`](../crates/ephyra/tests/passing_report.rs) catches `silent-passing-report`: in every capture mode of the Rust test harness, a passing test shows its report on request and its warnings always.
- [`what_a_coverage_report_says_is_true`](../crates/ephyra/tests/report_contract.rs) (module `source`) catches `unbracketed-coverage-credited-to-a-case`: for a generated coverage source, what the report, the targets and the grid say about each input's coverage is what that input ran, and coverage from calls the runner did not bracket is the run's, never an input's. The bug was introduced only to test the property and never shipped.
- [`headers_are_read_or_refused`](../crates/ephyra/src/coverage/profraw.rs) catches `profraw-v11-rejected`: over generated raw profiles of versions 10 and 11, of other versions and corrupt ones, the reader never panics, refuses every version not in its table, reads every intact profile of one that is back to its records, and every function's counters lie inside the counter section. The bug (a version table without 11, as in the PostgreSQL case study's parser) was injected only to test the property and never shipped.
- [`visualize_answers_only_requests_addressed_to_itself`](../crates/ephyra-cli/tests/serve_contract.rs) catches `visualize-accepts-any-host`: over generated `Host` and `Origin` values (loopback names in other cases, trailing dots, unbracketed IPv6, look-alike names, neighbouring ports, the bound port with a suffix, no port, `null`, two headers), `ephyra visualize` serves a request on any route (but `/api/events`, which streams) only when its one `Host` names it with the bound port, and changes state only for a POST whose `Origin` is `http://` and that `Host`, or that has none.
- [`lines_read_the_innermost_range_at_their_first_character`](../crates/ephyra/src/coverage/v8.rs) catches `range-spans-mark-whole-lines`: over generated JavaScript-like source (non-ASCII and astral characters, odd blanks and line terminators, comments) and generated V8 range trees, each line's count and function are what a slow reference reads at its first non-blank character, in UTF-16 offsets. The s4b spike made the bug first; here it was introduced only to test the property and never shipped.

## An entry

`regressions/<id>/` holds:

- `injection.patch`: the fix, reversed. Applying it puts the bug back. It is a unified diff
  from the repository root and touches implementation code only, not the regression test.
- `meta.json`, with these fields:

| field | meaning |
|---|---|
| `id` | the directory's name: what went wrong, in a few words |
| `title` | one line, as an issue title |
| `class` | the contract the bug breaks, shared by its siblings: `generator-domain`, `generator-spread`, `shrink-support`, `shrink-progress`, `shrink-termination`, `replay-isolation`, `replay-fidelity`, `replay-durability`, `verdict-return-value`, `verdict-evidence`, `verdict-discard`, `verdict-termination`, `verdict-time`, `report-message`, `report-failure-kept`, `report-replay`, `report-counterexample`, `report-survives`, `report-histogram`, `report-visibility`, `coverage-counts`, `coverage-reach`, `cli-index`, `macro-hygiene`, `visualize-run`, `visualize-origin`, `cli-run`, `report-function-names`, `server-exposure`, ... |
| `symptom` | `wrong-result`, `soundness-false-pass`, `false-failure`, `crash`, `non-termination`, `data-loss`, `security`, ... |
| `issue` | the GitHub issue, if there is one |
| `cause` | the root cause, in a sentence |
| `reported_by`, `fixed_by` | credit |
| `oracles` | the class properties that must fail with the injection: `{"target": "test:gen_contract", "name": "..."}` (`target` is `lib` or `test:<integration test>`; `package` defaults to `ephyra`; `features` is optional) |
| `regression` | the narrow test pinning the reported case; it must pass on the clean tree |
| `os` | optional: `linux`, `macos` or `windows`, for a bug that shows only there. Elsewhere the injection must still apply, but its tests are not run; `run.py --platform-only` runs just these entries |

A test counts as catching the injection when it fails, or when its binary dies while it runs
(`crashed`: an abort with the injection is not a pass). After a crash, `run.py` runs the
tests the crash cut short one at a time.

For a test that reads LLVM coverage counters, set `"features": "coverage"` and `"instrumented": true` in its `oracles` or `regression` entry. The runner builds that test binary with `-C instrument-coverage` and uses one test thread.

When a test name occurs in different builds, the matrix and JSON report show their flags.
Each entry must be caught by its own build. Only the instrumented verdict property checks
the wait for the coverage lock. To run both builds together, use
`python3 regressions/run.py --matrix coverage-setup-uses-run-time targeted-phase-ignores-discard-limit`.

## Adding a bug

1. Find the property for the bug's class, or write it, against the buggy code. See it fail.
2. Fix the bug. The property passes.
3. Write the narrow regression test for the reported case.
4. Make the entry. `injection.patch` is the fix reversed, restricted to implementation
   code. For a fix commit `F`: `git diff F F^ -- crates/ephyra/src`, without the hunks that
   add tests. Then write `meta.json`.
5. Run `python3 regressions/run.py <id> --matrix`.

## When a patch stops applying

The library changes and the patches don't. `run.py --check` lists the ones that no longer
apply. Re-derive such an entry on the current tree: write the change that puts the bug
back, by hand if the code moved. Then check it again. Don't delete an entry because its
patch went stale, because the bug it records can come back.
