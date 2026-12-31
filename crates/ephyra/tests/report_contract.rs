// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! One property: **what a report says is true.**
//!
//! A report is what a user acts on: they read the message, debug the counterexample, and
//! paste the replay point or the seed to get the failure back. Each case is a scripted
//! property over the values `0..16`: per value it passes, returns false, panics at one of
//! two sites written on one line, fails through `resume_unwind` after a panic it handled
//! itself, or fails through `resume_unwind` with a string payload; and the generator may
//! panic on some values. For every report:
//!
//! 1. the message is what the property does on the reported counterexample;
//! 2. the counterexample fails the way the input that was found did: the same kind and, for
//!    a panic, the same site (shrinking does not trade the failure for one nearby);
//! 3. replaying the reported point gives the same verdict and the same input, whatever the
//!    run's own seed (the point is the input: a run that only finds it again by searching
//!    from the same seed proves nothing);
//! 4. replaying the point after the generator or the property starts discarding its input
//!    says the input was discarded, and the run does not pass on it;
//! 5. rerunning the whole search with the reported seed finds the same input, also when
//!    the report came from a replay;
//! 6. the checkers of hooks (`check_shrinker`, `check_mutator`) report counterexamples
//!    inside the support they were given. A random mutator receives the configured
//!    filter limit. Replaying the reported point reproduces the mutator failure.
//!
//! A run that does not fail reports too. Each case also runs a property that passes or
//! discards, records a numeric feature, and sometimes has a zero time budget:
//!
//! 7. the summary line gives the run's verdict, counts and seed, and mentions the time
//!    budget only when it was reached;
//! 8. each feature summary counts every value the passing tests recorded, once: its count,
//!    minimum and maximum are theirs, its mean, median and 90th percentile lie among them,
//!    and its histogram puts each value in exactly one bucket between the minimum and the
//!    maximum, including near `2^53` and `f64::MAX`.
//!
//! No `check` runs inside a property (it deadlocks instrumented builds, #61): the cases
//! come from a seeded `Source`, and a failing case prints everything needed to rerun it.
//!
//! See CONTRIBUTING.md, "Bugs: a property for the class, and a regression entry".
use std::panic::{
    catch_unwind,
    resume_unwind,
};

use ephyra::{
    BoxGen,
    Config,
    GenExt,
    ReplayPoint,
    Report,
    Source,
    Status,
    TestResult,
    check,
    check_mutator,
    check_shrinker,
    gens,
    report::FailureKind,
};

const VALUES: u32 = 16;
const CASES: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Pass,
    False,
    /// The first of two panics on one line.
    SiteA,
    /// The second of two panics on one line.
    SiteB,
    /// A panic the property catches itself, then a failure through `resume_unwind`.
    HandledThenResumed,
    /// A failure through `resume_unwind` with a `String` payload.
    Resumed,
}

/// The message a failing outcome reports on `x`.
fn message(outcome: Outcome, x: u32) -> Option<String> {
    match outcome {
        Outcome::Pass | Outcome::False => None,
        Outcome::SiteA => Some(format!("site a on {x}")),
        Outcome::SiteB => Some(format!("site b on {x}")),
        Outcome::HandledThenResumed => Some(format!("worker failed on {x}")),
        Outcome::Resumed => Some(format!("payload of {x}")),
    }
}

/// How a failure is told apart from another, as the docs define it: its kind and, for a
/// panic, its site. Messages are not compared (they usually show the input), so the two
/// failures through `resume_unwind`, which have no site on this thread, are one way to fail.
fn way(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Pass => "pass",
        Outcome::False => "returned false",
        Outcome::SiteA => "panic at site a",
        Outcome::SiteB => "panic at site b",
        Outcome::HandledThenResumed | Outcome::Resumed => "panic with no site",
    }
}

/// Two panic sites on one line, as `a.unwrap() + b.expect("b")` puts them.
#[rustfmt::skip]
fn two_sites(x: u32, a: bool, b: bool) { if a { panic!("site a on {x}") } else if b { panic!("site b on {x}") } }

/// The scripted property.
fn property(outcome: Outcome, x: u32) -> bool {
    match outcome {
        Outcome::Pass => true,
        Outcome::False => false,
        Outcome::SiteA => {
            two_sites(x, true, false);
            true
        },
        Outcome::SiteB => {
            two_sites(x, false, true);
            true
        },
        Outcome::HandledThenResumed => {
            assert!(catch_unwind(|| panic!("handled inside the property")).is_err());
            resume_unwind(Box::new(format!("worker failed on {x}")))
        },
        Outcome::Resumed => resume_unwind(Box::new(format!("payload of {x}"))),
    }
}

#[derive(Clone, Debug)]
struct Case {
    seed: u64,
    tests: u64,
    outcomes: Vec<Outcome>,
    /// Values the generator panics on.
    generator_panics: Vec<bool>,
}

fn draw_case(g: &mut Source) -> Case {
    const ALL: [Outcome; 6] = [
        Outcome::Pass,
        Outcome::False,
        Outcome::SiteA,
        Outcome::SiteB,
        Outcome::HandledThenResumed,
        Outcome::Resumed,
    ];
    // mostly passing tables, each with a few failures of one or two kinds, so that
    // shrinking has a way to go and other kinds of failure lie on its way
    let kinds = [ALL[g.int(1usize..6)], ALL[g.int(1usize..6)]];
    let outcomes = (0..VALUES)
        .map(|_| if g.int(0u8..3) == 0 { kinds[g.int(0usize..2)] } else { Outcome::Pass })
        .collect();
    let generator_panics = (0..VALUES).map(|_| g.int(0u8..8) == 0 && g.int(0u8..3) == 0).collect();
    Case {
        seed: g.int(0u64..=u64::MAX),
        tests: [5, 20, 100][g.int(0usize..3)],
        outcomes,
        generator_panics,
    }
}

fn generator(case: &Case) -> BoxGen<u32> {
    let panics = case.generator_panics.clone();
    gens::int(0..VALUES)
        .iso(
            move |x| {
                assert!(!panics[x as usize], "the generator cannot make {x}");
                x
            },
            |x: &u32| *x,
        )
        .boxed()
}

fn run(case: &Case, config: &Config) -> Report {
    let outcomes = case.outcomes.clone();
    check(config, generator(case), move |x| property(outcomes[x as usize], x))
}

fn config(case: &Case) -> Config {
    Config::default().tests(case.tests).no_regressions()
}

/// The value a counterexample's `Debug` text shows.
fn value(debug: &str) -> u32 {
    debug.parse().unwrap_or_else(|_| panic!("not a u32: {debug}"))
}

/// Clauses 1-4 for one case.
fn report_is_true(case: &Case) -> Result<(), String> {
    let first = run(case, &config(case).seed(case.seed));
    match first.status {
        Status::Failed => {
            let failure = first.failure.as_ref().expect("a failed run has a failure");
            let original = value(&failure.original.debug);
            let shrunk = failure.shrunk.as_ref().map_or(original, |s| value(&s.debug));
            let (found, reported) =
                (case.outcomes[original as usize], case.outcomes[shrunk as usize]);
            // 1
            if failure.message != message(reported, shrunk) {
                return Err(format!(
                    "message {:?}, but the property on {shrunk} fails with {:?}",
                    failure.message,
                    message(reported, shrunk)
                ));
            }
            if failure.flaky {
                return Err(format!(
                    "FLAKY, but the property is deterministic ({reported:?} on {shrunk})"
                ));
            }
            // 2
            if way(found) != way(reported) {
                return Err(format!(
                    "{original} failed with {found:?}, shrunk to {shrunk}, which fails with {reported:?}"
                ));
            }
            // 3
            let point = failure.replay.ok_or("a failure with no replay point")?;
            let replayed = run(case, &config(case).seed(case.seed.wrapping_add(1)).replay(point));
            let again = replayed.failure.as_ref().map(|f| value(&f.original.debug));
            if replayed.status != Status::Failed || again != Some(original) {
                return Err(format!(
                    "replaying {}:{} gave {:?} on {again:?}, not the failure on {original}",
                    point.seed, point.iteration, replayed.status
                ));
            }
            // 4: replaying the point after the generator or the property starts rejecting
            // its input says it was discarded, and the run does not pass on it
            for reject_in_generator in [false, true] {
                let generator =
                    gens::constant(original).filter("excluded", move |_| !reject_in_generator);
                let config = config(case).tests(0).replay(point);
                let replay = check(&config, generator, |_| TestResult::discard("excluded"));
                let warned = replay.health.iter().any(|w| w.kind == "replay_discarded");
                let recorded = replay.replay.as_ref().is_some_and(|r| r.discarded);
                let text = replay.to_string();
                if !warned
                    || !recorded
                    || replay.status == Status::Passed
                    || text.contains(&format!("replay point {point} passed"))
                {
                    return Err(format!("replay claimed a discarded input passed: {replay}"));
                }
            }
            // 5: a report that came from a replay names the seed that reproduces it
            let from_replay = run(case, &config(case).replay(point));
            let rerun = run(case, &config(case).seed(from_replay.seed));
            let rerun_original = rerun.failure.as_ref().map(|f| value(&f.original.debug));
            if rerun_original != Some(original) {
                return Err(format!(
                    "a replay of {}:{} reported seed {}; rerunning it found {rerun_original:?}, not {original}",
                    point.seed, point.iteration, from_replay.seed
                ));
            }
            Ok(())
        },
        Status::Aborted => {
            let abort = first.abort.as_ref().expect("an aborted run has an abort");
            // 3, for an abort: the point it printed aborts again
            let point = ReplayPoint { seed: first.seed, iteration: abort.iteration };
            let replayed = run(case, &config(case).seed(case.seed.wrapping_add(1)).replay(point));
            if replayed.status != Status::Aborted {
                return Err(format!(
                    "aborted at {}:{} ({}), but replaying that point gave {:?}",
                    point.seed, point.iteration, abort.message, replayed.status
                ));
            }
            Ok(())
        },
        _ => Ok(()),
    }
}

/// Clause 6: a checker given a hook that leaves the support reports a counterexample inside
/// it. `escape` is the value the hook offers, inside or outside `lo..=hi`.
fn checkers_report_inside_the_support(g: &mut Source) -> Result<(), String> {
    let lo = g.int(0i32..=50);
    let hi = lo + g.int(0i32..=50);
    let escape = g.int(-20i32..=120);
    let inside = move |x: &i32| (lo..=hi).contains(x);
    let attempts = g.int(1..=200);
    let config =
        Config::default().seed(g.int(..)).tests(50).filter_max_attempts(attempts).no_regressions();
    let shrinker = gens::int(lo..=hi).with_shrink(move |x, visit| {
        if *x != escape { visit(escape) } else { std::ops::ControlFlow::Continue(()) }
    });
    let mutator = gens::int(lo..=hi)
        .with_mutate(move |x, source| {
            assert_eq!(source.filter_max_attempts(), attempts);
            if source.bool() { escape } else { *x }
        })
        .boxed();
    let checked = check_mutator(&config, mutator.clone(), inside);
    if let Some(failure) = &checked.failure {
        if failure.flaky || failure.kind == FailureKind::Panic || inside(&escape) {
            return Err(format!("unexpected mutator failure: {checked}"));
        }
        let point = failure.replay.ok_or("mutator failure without a replay point")?;
        let replay = config.clone().seed(point.seed.wrapping_add(1)).tests(0).replay(point);
        let replayed = check_mutator(&replay, mutator, inside);
        let again = replayed.failure.as_ref().ok_or("mutator failure did not replay")?;
        if again.flaky
            || again.counterexample() != failure.counterexample()
            || again.message != failure.message
        {
            return Err(format!("mutator failure changed on replay: {checked}\n{replayed}"));
        }
    }
    let reports = [
        ("check_shrinker", check_shrinker(&config, shrinker, inside, |x| x.unsigned_abs() as u64)),
        ("check_mutator", checked),
    ];
    for (name, report) in reports {
        let Some(failure) = &report.failure else { continue };
        let shown = failure.shrunk.as_ref().unwrap_or(&failure.original);
        let x: i32 = shown.debug.parse().map_err(|_| format!("{name}: {}", shown.debug))?;
        if !inside(&x) {
            return Err(format!("{name} on int({lo}..={hi}) reported {x}, outside the support"));
        }
    }
    Ok(())
}

/// Feature values that are hard to summarise: near `2^53`, where adding one no longer moves
/// a float, near `f64::MAX`, where the span overflows, and fractions that round between
/// bucket edges.
fn draw_feature_values(g: &mut Source) -> Vec<Option<f64>> {
    let centers = [0.0, 0.1, -(2f64.powi(53)), 1e16, f64::MAX, f64::MIN];
    let center = if g.bool() { centers[g.int(0usize..centers.len())] } else { g.f64() };
    let scales = [1.0, 0.01, 0.1, 5e-324, 1e14, 1e307];
    let scale = scales[g.int(0usize..scales.len())];
    let integral = g.bool();
    (0..VALUES)
        .map(|_| {
            let offset = if integral { f64::from(g.int(-20i32..=20)) } else { g.f64() };
            Some(center + scale * offset).filter(|v| v.is_finite())
        })
        .collect()
}

/// Clauses 7 and 8 for a run that does not fail: its summary line and its feature summaries
/// are what its tests did.
fn summaries_are_true(g: &mut Source) -> Result<(), String> {
    let values = draw_feature_values(g);
    let discards: Vec<bool> = (0..VALUES).map(|_| g.int(0u8..4) == 0).collect();
    let budget = g.int(0u8..4) == 0;
    let mut config = Config::default().seed(g.int(..)).tests(g.int(1u64..=60)).no_regressions();
    if budget {
        config = config.budget(std::time::Duration::ZERO);
    }
    let passed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let report = {
        let (values, discards, passed) = (values.clone(), discards.clone(), passed.clone());
        check(&config, gens::int(0..VALUES), move |x| {
            if let Some(v) = values[x as usize] {
                ephyra::feature("v", v);
            }
            if discards[x as usize] {
                return TestResult::discard("skipped");
            }
            passed.lock().unwrap().extend(values[x as usize]);
            TestResult::Pass
        })
    };
    let passed = std::mem::take(&mut *passed.lock().unwrap());
    // 7: the first line says what the fields say, and names the budget only when it was
    // reached; it does not say the budget stopped a run that gave up for its own reasons
    let text = report.to_string();
    let head = text.lines().next().unwrap_or_default();
    let said = match report.status {
        Status::Passed => {
            format!(
                "ok, {} tests passed ({} distinct, {} discarded)",
                report.tests, report.unique_tests, report.discarded
            )
        },
        Status::GaveUp => {
            format!(
                "GAVE UP after {} discarded inputs ({} tests passed)",
                report.discarded, report.tests
            )
        },
        status => return Err(format!("a run that cannot fail ended {status:?}: {report}")),
    };
    if !head.contains(&said)
        || !head.contains(&format!("seed {}", report.seed))
        || head.contains("(time budget reached)") != report.stopped_by_budget
        || (report.stopped_by_budget && !budget)
    {
        return Err(format!("the summary line does not say what the run did: {head}\n{report:?}"));
    }
    // 8: a feature summary counts every value a passing test recorded, once
    let Some(summary) = report.features.get("v") else {
        return if passed.is_empty() { Ok(()) } else { Err(format!("no summary of {passed:?}")) };
    };
    let (min, max) = passed
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    let at = |q: f64| passed.contains(&q);
    if summary.count != passed.len() as u64
        || (summary.min, summary.max) != (min, max)
        || !(min..=max).contains(&summary.mean)
        || !at(summary.median)
        || !at(summary.p90)
    {
        return Err(format!("{summary:?} does not summarise {passed:?}"));
    }
    let buckets = &summary.histogram;
    if !(1..=8).contains(&buckets.len())
        || buckets[0].from != min
        || buckets[buckets.len() - 1].to != max
    {
        return Err(format!("histogram {buckets:?} does not span {min}..={max}"));
    }
    for (i, bucket) in buckets.iter().enumerate() {
        // a bucket holds `from..=to`, but a value on a shared edge belongs to the next one
        let next = buckets.get(i + 1).map_or(f64::INFINITY, |next| next.from);
        let holds = |v: f64| bucket.from <= v && v <= bucket.to && v < next;
        let count = passed.iter().filter(|&&v| holds(v)).count() as u64;
        if !(bucket.from <= bucket.to && bucket.to <= next) || count != bucket.count {
            return Err(format!("bucket {i} of {buckets:?} holds {count} of {passed:?}"));
        }
    }
    if buckets.iter().map(|b| b.count).sum::<u64>() != summary.count {
        return Err(format!("histogram {buckets:?} does not count {passed:?} once each"));
    }
    Ok(())
}

#[test]
fn what_a_report_says_is_true() {
    let mut g = Source::new(58, 0);
    for i in 0..CASES {
        let case = draw_case(&mut g);
        if let Err(why) = report_is_true(&case) {
            panic!("case {i}: {why}\n{case:?}");
        }
        if let Err(why) = checkers_report_inside_the_support(&mut g) {
            panic!("case {i}: {why}");
        }
        if let Err(why) = summaries_are_true(&mut g) {
            panic!("case {i}: {why}");
        }
    }
}

/// What a report says about coverage from a [coverage source](ephyra::coverage::source)
/// is true.
///
/// Each case is a scripted worker, faked in this process, that feeds the generic wire
/// format to a real [`WireCoverage`](ephyra::coverage::wire::WireCoverage): a table of
/// functions announced at its first reply or only when first hit (so the model grows
/// during the run), the lines each value of `0..16` runs with their counts, values
/// whose coverage is lost (the worker "timed out"), values that fail, with or without
/// counts, and in novelty-only mode (each line reported once). A watcher between the
/// runner and the source records which calls the runner bracketed as inputs, so the
/// expected report is computed from what the fake worker sent, and nothing else:
///
/// 9. the summary's inputs, missing inputs, functions and counters (reached and in
///    total), never-reached functions and novel inputs are those of the inputs, and the
///    calls the runner did not bracket (its rerun of a failing input) count as reached
///    but credit no input: **coverage from unbracketed calls is credited to the run,
///    never to a case**;
/// 10. each target's hits, first hit, entering inputs and "reached outside the inputs"
///     are what the inputs did;
/// 11. the grid's JSON gives every line the inputs and executions that reached it,
///     marks lines reached only outside the inputs, embeds no file contents (no reader
///     is installed), and names the source;
/// 12. the `coverage source:` and `missing coverage:` lines and the JSON fields say what
///     the source is, and fault localization is reported exactly when the run failed and
///     the source is not novelty-only (and said to be unavailable when it is).
#[cfg(feature = "coverage-model")]
mod source {
    use std::{
        collections::{
            BTreeMap,
            BTreeSet,
        },
        sync::{
            Arc,
            Mutex,
        },
    };

    use {
        ephyra::{
            Config,
            Source,
            Status,
            check,
            config::{
                CoverageTarget,
                SourceHandle,
            },
            coverage::{
                CaseCoverage,
                CoverageSource,
                Delta,
                Model,
                SourceInfo,
                wire::WireCoverage,
            },
            gens,
        },
        serde_json::{
            Value,
            json,
        },
    };

    const VALUES: usize = 16;
    const FILES: [&str; 3] = ["/w/app/alpha.py", "/w/app/beta.py", "rel/gamma.py"];

    #[derive(Clone, Debug)]
    struct Function {
        file: usize,
        name: String,
        lines: Vec<u32>,
        /// Announced in the first reply, else when first hit.
        at_start: bool,
    }

    #[derive(Clone, Debug)]
    struct Script {
        seed: u64,
        tests: u64,
        functions: Vec<Function>,
        /// Per value: the (function, line index, count) it runs.
        runs: Vec<Vec<(usize, usize, u64)>>,
        fails: Vec<bool>,
        lost: Vec<bool>,
        counts: bool,
        novelty: bool,
        locate: bool,
        target: Option<CoverageTarget>,
    }

    fn draw(g: &mut Source) -> Script {
        let n = g.int(0usize..=5);
        let mut next_line = [1u32; 3];
        let functions: Vec<Function> = (0..n)
            .map(|i| {
                let file = g.int(0usize..3);
                let len = g.int(1u32..=4);
                let lines = (next_line[file]..next_line[file] + len).collect();
                next_line[file] += len + g.int(0u32..3);
                Function { file, name: format!("m::f{i}"), lines, at_start: g.bool() }
            })
            .collect();
        let counts = g.bool();
        let runs = (0..VALUES)
            .map(|_| {
                let mut run = Vec::new();
                for (fi, f) in functions.iter().enumerate() {
                    if g.int(0u8..3) == 0 {
                        continue;
                    }
                    for li in 0..f.lines.len() {
                        if g.bool() {
                            run.push((fi, li, [1, 2, 5, 40, u64::MAX][g.int(0usize..5)]));
                        }
                    }
                }
                run
            })
            .collect();
        let target = match g.int(0u8..4) {
            0 => None,
            1 => Some(CoverageTarget::new("nowhere.py", 1..=3)),
            _ => {
                let file = FILES[g.int(0usize..3)];
                let line = g.int(1u32..=12);
                Some(CoverageTarget::new(file, line..=line + g.int(0u32..2)))
            },
        };
        Script {
            seed: g.int(..),
            tests: g.int(5u64..=40),
            functions,
            runs,
            fails: (0..VALUES).map(|_| g.int(0u8..6) == 0).collect(),
            lost: (0..VALUES).map(|_| g.int(0u8..5) == 0).collect(),
            counts,
            novelty: g.int(0u8..3) == 0,
            locate: g.bool(),
            target,
        }
    }

    /// One call the fake worker answered: the counters (function, line index) and
    /// counts it sent, whether its coverage was lost, and whether the runner had
    /// bracketed it as an input.
    #[derive(Clone, Debug)]
    struct Call {
        sent: Vec<(usize, usize, u64)>,
        lost: bool,
        bracketed: bool,
    }

    /// The fake worker: it numbers its counters in the order it announces functions.
    struct Fake {
        script: Script,
        wire: Arc<WireCoverage>,
        replied: bool,
        files_sent: Vec<usize>,
        offset: BTreeMap<usize, usize>,
        next: usize,
        reported: BTreeSet<(usize, usize)>,
        calls: Vec<Call>,
        open: Arc<Mutex<bool>>,
    }

    impl Fake {
        fn announce(&mut self, fi: usize, files: &mut Vec<Value>, table: &mut Vec<Value>) {
            if self.offset.contains_key(&fi) {
                return;
            }
            let f = &self.script.functions[fi];
            let file_id = match self.files_sent.iter().position(|&x| x == f.file) {
                Some(id) => id,
                None => {
                    self.files_sent.push(f.file);
                    files.push(json!(FILES[f.file]));
                    self.files_sent.len() - 1
                },
            };
            table.push(json!([file_id, f.name, f.lines]));
            self.offset.insert(fi, self.next);
            self.next += f.lines.len();
        }

        fn call(&mut self, x: usize) -> bool {
            let (mut files, mut table, mut hits) = (Vec::new(), Vec::new(), Vec::new());
            let mut cov = serde_json::Map::new();
            if !self.replied {
                self.replied = true;
                cov.insert(
                    "source".into(),
                    json!({"name": "fake (lines)", "counts": self.script.counts, "novelty": self.script.novelty}),
                );
                for fi in 0..self.script.functions.len() {
                    if self.script.functions[fi].at_start {
                        self.announce(fi, &mut files, &mut table);
                    }
                }
            }
            let mut sent = Vec::new();
            for &(fi, li, count) in &self.script.runs[x].clone() {
                if self.script.novelty && !self.reported.insert((fi, li)) {
                    continue;
                }
                self.announce(fi, &mut files, &mut table);
                hits.push(json!([self.offset[&fi] + li, count]));
                sent.push((fi, li, count));
            }
            cov.insert("files".into(), json!(files));
            cov.insert("t".into(), json!(table));
            cov.insert("h".into(), json!(hits));
            self.wire.reply(Some(&json!({"cov": cov})));
            let lost = self.script.lost[x];
            if lost {
                self.wire.failed("the fake worker timed out");
            }
            let bracketed = *self.open.lock().unwrap();
            self.calls.push(Call { sent, lost, bracketed });
            !self.script.fails[x]
        }
    }

    /// Between the runner and the wire source: says whether an input is open.
    struct Watcher {
        wire: Arc<WireCoverage>,
        open: Arc<Mutex<bool>>,
    }

    impl CoverageSource for Watcher {
        fn info(&self) -> SourceInfo {
            self.wire.info()
        }

        fn model(&self) -> Arc<Model> {
            self.wire.model()
        }

        fn start_run(&self) {
            self.wire.start_run()
        }

        fn begin_case(&self) -> Delta {
            *self.open.lock().unwrap() = true;
            self.wire.begin_case()
        }

        fn end_case(&self) -> CaseCoverage {
            *self.open.lock().unwrap() = false;
            self.wire.end_case()
        }

        fn end_run(&self) -> Delta {
            self.wire.end_run()
        }

        fn failure_location(&self) -> Option<(String, u32)> {
            self.wire.failure_location()
        }
    }

    /// AFL's hit-count classes, as the docs give them.
    fn bucket(count: u64) -> u8 {
        match count {
            0 => 0,
            1..=3 => count as u8,
            4..=7 => 4,
            8..=15 => 5,
            16..=31 => 6,
            32..=127 => 7,
            _ => 8,
        }
    }

    fn check_case(script: &Script, dir: &std::path::Path) -> Result<(), String> {
        let wire = Arc::new(WireCoverage::new());
        let open = Arc::new(Mutex::new(false));
        let watcher = Watcher { wire: Arc::clone(&wire), open: Arc::clone(&open) };
        let mut config = Config::default()
            .seed(script.seed)
            .tests(script.tests)
            .no_regressions()
            .name("source_case")
            .coverage_source(SourceHandle::new(Arc::new(watcher)));
        config.coverage.targets_file = None;
        config.coverage.targets = script.target.iter().cloned().collect();
        config.coverage.html = Some(dir.to_path_buf());
        config.locate.enabled = script.locate;
        let fake = Arc::new(Mutex::new(Fake {
            script: script.clone(),
            wire,
            replied: false,
            files_sent: Vec::new(),
            offset: BTreeMap::new(),
            next: 0,
            reported: BTreeSet::new(),
            calls: Vec::new(),
            open,
        }));
        let report = {
            let fake = Arc::clone(&fake);
            check(&config, gens::int(0usize..VALUES), move |x| fake.lock().unwrap().call(x))
        };
        let fake = fake.lock().unwrap();
        let functions = &script.functions;
        let announced: BTreeSet<usize> = fake.offset.keys().copied().collect();
        let line = |fi: usize, li: usize| (FILES[functions[fi].file], functions[fi].lines[li]);
        // What the inputs did, and what calls outside them reached.
        let inputs: Vec<&Call> = fake.calls.iter().filter(|c| c.bracketed && !c.lost).collect();
        let missing = fake.calls.iter().filter(|c| c.bracketed && c.lost).count() as u64;
        let mut by_line: BTreeMap<(&str, u32), (u64, u64)> = BTreeMap::new();
        let mut outside: BTreeSet<(&str, u32)> = BTreeSet::new();
        for call in &fake.calls {
            if !call.bracketed {
                outside.extend(call.sent.iter().map(|&(fi, li, _)| line(fi, li)));
            }
        }
        let mut novel = 0;
        let mut classes: BTreeMap<(usize, usize), u8> = BTreeMap::new();
        for call in &inputs {
            let mut new = false;
            for &(fi, li, count) in &call.sent {
                let count = if script.counts { count } else { 1 };
                let entry = by_line.entry(line(fi, li)).or_default();
                entry.0 += 1;
                entry.1 = entry.1.saturating_add(count);
                let class = classes.entry((fi, li)).or_default();
                if bucket(count) > *class {
                    *class = bucket(count);
                    new = true;
                }
            }
            novel += u64::from(new);
        }
        let reached = |l: (&str, u32)| by_line.contains_key(&l) || outside.contains(&l);
        let fn_reached = |fi: usize| (0..functions[fi].lines.len()).any(|li| reached(line(fi, li)));

        let text = report.to_string();
        let coverage = report.coverage.as_ref().ok_or("no coverage summary")?;
        // 9
        let total: usize = announced.iter().map(|&fi| functions[fi].lines.len()).sum();
        let hit = announced
            .iter()
            .flat_map(|&fi| (0..functions[fi].lines.len()).map(move |li| (fi, li)))
            .filter(|&(fi, li)| reached(line(fi, li)))
            .count();
        let reached_fns = announced.iter().filter(|&&fi| fn_reached(fi)).count();
        let unreached: Vec<String> = announced
            .iter()
            .filter(|&&fi| !fn_reached(fi))
            .map(|&fi| functions[fi].name.clone())
            .collect();
        let got = (
            coverage.inputs,
            coverage.missing,
            coverage.functions_total,
            coverage.functions_reached,
            coverage.counters_total,
            coverage.counters_hit,
            coverage.novel_inputs,
        );
        let want =
            (inputs.len() as u64, Some(missing), announced.len(), reached_fns, total, hit, novel);
        if got != want || coverage.unreached != unreached {
            return Err(format!(
                "summary (inputs, missing, functions, reached, counters, hit, novel) {got:?} \
                 unreached {:?}, but the inputs say {want:?} unreached {unreached:?}",
                coverage.unreached
            ));
        }
        // 10
        if let Some(target) = &script.target {
            let outcome = coverage.targets.first().ok_or("no target outcome")?;
            // In the model's order: the order the worker announced them in.
            let mut owners: Vec<usize> = announced
                .iter()
                .copied()
                .filter(|&fi| {
                    FILES[functions[fi].file] == target.file
                        && functions[fi]
                            .lines
                            .iter()
                            .any(|l| (target.begin_line..=target.end_line).contains(l))
                })
                .collect();
            owners.sort_by_key(|fi| fake.offset[fi]);
            let in_target = |fi: usize, li: usize| {
                owners.contains(&fi)
                    && (target.begin_line..=target.end_line).contains(&functions[fi].lines[li])
            };
            let hits: Vec<usize> = inputs
                .iter()
                .enumerate()
                .filter(|(_, c)| c.sent.iter().any(|&(fi, li, _)| in_target(fi, li)))
                .map(|(i, _)| i + 1)
                .collect();
            let entering = inputs
                .iter()
                .filter(|c| c.sent.iter().any(|&(fi, _, _)| owners.contains(&fi)))
                .count();
            let outside_hit = fake
                .calls
                .iter()
                .any(|c| !c.bracketed && c.sent.iter().any(|&(fi, li, _)| in_target(fi, li)));
            let names: Vec<String> = owners.iter().map(|&fi| functions[fi].name.clone()).collect();
            let got = (
                outcome.functions.clone(),
                outcome.hits,
                outcome.first_hit_at,
                outcome.function_inputs,
                outcome.outside,
            );
            let want = (
                names,
                hits.len() as u64,
                hits.first().map(|&i| i as u64),
                entering as u64,
                outside_hit,
            );
            if got != want {
                return Err(format!(
                    "target {target}: (functions, hits, first, entering, outside) {got:?}, \
                     but the inputs say {want:?}"
                ));
            }
            if !text.contains(&format!("  target {target}: ")) {
                return Err(format!("the text names no target {target}"));
            }
        }
        // 11
        let page = report.coverage_html.as_ref().ok_or("no grid written")?;
        let html = std::fs::read_to_string(page).map_err(|e| e.to_string())?;
        let data = html
            .split("<script id=\"data\" type=\"application/json\">")
            .nth(1)
            .and_then(|rest| rest.split("</script>").next())
            .ok_or("no data in the grid")?;
        let data: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
        if data["source"] != json!("fake (lines)")
            || data["has_counts"] != json!(script.counts)
            || data["novelty_only"] != json!(script.novelty)
            || data["functions_reached"] != json!(reached_fns)
        {
            return Err(format!("the grid's facts are wrong: {}", data["source"]));
        }
        let mut seen = 0;
        for file in data["files"].as_array().ok_or("no files")? {
            if !file["source"].is_null() {
                return Err(format!("the grid embedded {} with no reader", file["path"]));
            }
            let path = file["path"].as_str().ok_or("a file with no path")?;
            for function in file["functions"].as_array().ok_or("no functions")? {
                for row in function["lines"].as_array().ok_or("no lines")? {
                    seen += 1;
                    let l = (path, row[0].as_u64().ok_or("no line")? as u32);
                    let (inputs, count) = by_line.get(&l).copied().unwrap_or((0, 0));
                    let mut want = vec![json!(l.1), json!(inputs), json!(count)];
                    if inputs == 0 && outside.contains(&l) {
                        want.push(json!(1));
                    }
                    if *row != json!(want) {
                        return Err(format!(
                            "grid line {l:?} is {row}, but the inputs say {want:?}"
                        ));
                    }
                }
            }
        }
        if seen != total {
            return Err(format!("the grid shows {seen} lines of {total}"));
        }
        // 12
        let said = format!(
            "  coverage source: fake (lines){}{}\n  missing coverage: {missing} inputs\n",
            if script.counts { "" } else { ", no counts" },
            if script.novelty { ", novelty only" } else { "" }
        );
        let json: Value = serde_json::from_str(&report.to_json()).map_err(|e| e.to_string())?;
        let fields = (
            &json["coverage"]["source"],
            &json["coverage"]["has_counts"],
            &json["coverage"]["missing"],
        );
        if !text.contains(&said)
            || fields != (&json!("fake (lines)"), &json!(script.counts), &json!(missing))
        {
            return Err(format!("the source is misreported: {fields:?}\n{text}"));
        }
        let failed = report.status == Status::Failed;
        let unavailable = report.health.iter().any(|w| w.kind == "locate_unavailable");
        let locatable = failed && script.locate && !script.novelty;
        if report.locate.is_some() != locatable
            || unavailable != (failed && script.locate && script.novelty)
        {
            return Err(format!(
                "fault localization {:?} (unavailable: {unavailable}) for a run that failed: {failed}",
                report.locate.as_ref().map(|l| l.suspects.len())
            ));
        }
        Ok(())
    }

    #[test]
    fn what_a_coverage_report_says_is_true() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = Source::new(61, 0);
        for i in 0..150 {
            let script = draw(&mut g);
            if let Err(why) = check_case(&script, dir.path()) {
                panic!("source case {i}: {why}\n{script:?}");
            }
        }
    }
}
