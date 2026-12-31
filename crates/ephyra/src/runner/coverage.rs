// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The coverage side of a run: per-input tracking, the targets, fault
//! localization, the grid page and the coverage part of the report.

use std::{
    collections::BTreeMap,
    fmt::Debug,
};

#[cfg(feature = "coverage-model")]
use {
    super::exec::{
        At,
        Signature,
    },
    crate::{
        Source,
        config::SourceHandle,
        coverage::{
            CaseCoverage,
            Delta,
            in_process,
            model::Model,
        },
        report::Location,
        source::mix,
    },
    std::sync::Arc,
};
use {
    super::{
        Outcome,
        Run,
        Testable,
        panic::PanicInfo,
    },
    crate::Gen,
};

/// Per-run coverage state: the model the run reads, the tracker, the
/// fault-localization spectrum and the signature of the failure being
/// localized, and the coverage source when coverage comes from one.
#[cfg(feature = "coverage-model")]
#[derive(Default)]
pub(super) struct CoverageState {
    /// The model the tracker, spectrum, targets and grid were made from;
    /// set whenever the tracker is.
    pub(super) model: Option<Arc<Model>>,
    pub(super) tracker: Option<crate::coverage::tracker::Tracker>,
    pub(super) spectrum: Option<crate::coverage::locate::Spectrum>,
    pub(super) targets: Option<crate::coverage::targets::Targets>,
    pub(super) grid: Option<crate::coverage::grid::Grid>,
    pub(super) signature: Option<Signature>,
    /// Where coverage comes from, when not from this binary's counters.
    pub(super) source: Option<SourceHandle>,
    /// Inputs whose coverage the source lost, and why the first one was.
    missing: u64,
    first_missing: Option<String>,
    /// Where, by the source, the latest input failing like the first failed:
    /// the minimal one once shrinking ends.
    failed_at: Option<(String, u32)>,
    /// Fault localization has begun: `failed_at` is the minimal input's and
    /// stays so.
    pub(super) prior_fixed: bool,
    /// The source's model once changed other than by growing.
    regrown: bool,
}

/// What [`CoverageState::begin`] took before an input ran.
#[cfg(feature = "coverage-model")]
pub(super) enum Before {
    InProcess(in_process::Before),
    Source,
}

#[cfg(feature = "coverage-model")]
impl CoverageState {
    pub(super) fn begin(&mut self) -> Option<Before> {
        self.tracker.as_ref()?;
        let Some(source) = self.source.clone() else {
            return self
                .tracker
                .as_ref()
                .and_then(|t| in_process::begin(t.window()))
                .map(Before::InProcess);
        };
        let outside = source.0.begin_case();
        self.credit_run(&outside);
        Some(Before::Source)
    }

    /// Follow the source's model if it grew: re-run selection over the new
    /// functions, resolve the targets against them and widen the spectrum.
    fn follow_growth(&mut self) {
        let (Some(source), Some(old)) = (&self.source, &self.model) else {
            return;
        };
        let new = source.0.model();
        if Arc::ptr_eq(&new, old) {
            return;
        }
        let from = old.functions().len();
        // Functions without code follow those with code in a model's
        // indices, so only a model without them can grow in place; it may
        // gain them as it grows (an LLVM child's, when first built).
        let grew = new.functions().len() >= from
            && new.functions()[..from] == *old.functions()
            && old.absent_in("").is_empty();
        if !grew {
            self.regrown = true;
            return;
        }
        let source = source.clone();
        let (target_fns, target_absent) = self
            .targets
            .as_mut()
            .map(|t| (t.grow(&new, from), t.gain_absent(&new)))
            .unwrap_or_default();
        if let Some(tracker) = self.tracker.as_mut() {
            let added = tracker.grow(&new, &target_fns);
            tracker.select_absent(&new, &target_absent);
            if let Some(spectrum) = self.spectrum.as_mut() {
                spectrum.extend(&new, &added);
            }
            source.0.select(tracker.window().clone());
        }
        self.model = Some(new);
    }

    /// Credit the run, and no input, with the coverage of calls the runner
    /// did not bracket.
    fn credit_run(&mut self, outside: &Delta) {
        self.follow_growth();
        if outside.is_empty() {
            return;
        }
        let (Some(model), Some(tracker)) = (self.model.as_deref(), self.tracker.as_mut()) else {
            return;
        };
        tracker.credit_run(outside);
        if let Some(targets) = self.targets.as_mut() {
            targets.credit_run(model, outside);
        }
        if let Some(grid) = self.grid.as_mut() {
            grid.credit_run(model, outside, tracker.selected());
        }
    }

    /// Record what an input did: whether it reached new coverage and, when
    /// asked, the source lines it executed. Passing runs and runs failing
    /// like the first failure feed the spectrum; discards and other failures
    /// do not. `signature` is the input's failure as the run names it (what
    /// the shrinker compares), `None` when it did not fail.
    pub(super) fn end(
        &mut self,
        before: Option<Before>,
        result: &Result<Outcome, PanicInfo>,
        signature: Option<&Signature>,
        want_lines: bool,
    ) -> Covered {
        let Some(before) = before else {
            return Covered::default();
        };
        let (delta, row) = match before {
            Before::InProcess(before) => {
                let Some(tracker) = self.tracker.as_ref() else {
                    return Covered::default();
                };
                let delta = in_process::end(before, tracker.window());
                (delta, self.row(result, signature))
            },
            Before::Source => {
                let Some(source) = self.source.clone() else {
                    return Covered::default();
                };
                let case = source.0.end_case();
                // Whatever the input's coverage, which may be missing: a first
                // failure whose coverage was lost is still the failure the
                // spectrum follows.
                let row = self.row(result, signature);
                // A failure like the first moves the prior to where it failed.
                if row == Some(true) && !self.prior_fixed {
                    self.failed_at = source.0.failure_location();
                }
                self.follow_growth();
                match case {
                    CaseCoverage::Hits(delta) => (delta, row),
                    CaseCoverage::Missing(why) => {
                        self.missing += 1;
                        self.first_missing.get_or_insert(why);
                        return Covered::default();
                    },
                }
            },
        };
        let (Some(model), Some(tracker)) = (self.model.as_deref(), self.tracker.as_mut()) else {
            return Covered::default();
        };
        let observation = tracker.observe(delta);
        let target_hit = self
            .targets
            .as_mut()
            .is_some_and(|t| t.observe(model, &observation.delta, tracker.inputs()));
        if let Some(grid) = self.grid.as_mut() {
            grid.observe(model, &observation.delta, tracker.selected());
        }
        let lines = want_lines
            .then(|| crate::coverage::lines_hit(model, &observation.delta, tracker.selected()))
            .flatten();
        if let (Some(spectrum), Some(failing)) = (self.spectrum.as_mut(), row) {
            spectrum.observe(model, &observation.delta, failing);
        }
        Covered { novelty: observation.novelty + u32::from(target_hit), lines }
    }

    /// The spectrum row an input with `result` gives: `Some(false)` when it
    /// passed, `Some(true)` when it failed like the first failure (which it
    /// may be: then its signature is kept), `None` otherwise or without a
    /// spectrum.
    fn row(
        &mut self,
        result: &Result<Outcome, PanicInfo>,
        signature: Option<&Signature>,
    ) -> Option<bool> {
        self.spectrum.as_ref()?;
        let Some(signature) = signature else {
            return matches!(result, Ok(Outcome::Pass)).then_some(false);
        };
        match &self.signature {
            Some(first) if first != signature => return None,
            Some(_) => {},
            None => self.signature = Some(signature.clone()),
        }
        Some(true)
    }

    /// Whether fault localization can say anything: there is a spectrum, and
    /// the source does not report each line only once per run.
    fn can_locate(&self) -> bool {
        self.spectrum.is_some() && !self.source.as_ref().is_some_and(|s| s.0.info().novelty_only)
    }

    /// The prior for fault localization: the source's location of the
    /// failure when coverage comes from a source, else the panic site.
    fn prior<'a>(&'a self, panic: Option<&'a Location>) -> Option<(&'a str, u32)> {
        match &self.source {
            Some(_) => self.failed_at.as_ref().map(|(file, line)| (file.as_str(), *line)),
            None => panic.map(|l| (l.file.as_str(), l.line)),
        }
    }
}

/// What [`CoverageState::end`] learned about one input.
#[derive(Default)]
pub(super) struct Covered {
    /// Counters, hit-count classes and targets reached for the first time.
    pub(super) novelty: u32,
    pub(super) lines: Option<BTreeMap<String, Vec<u32>>>,
}

#[cfg(not(feature = "coverage-model"))]
#[derive(Default)]
pub(super) struct CoverageState {}

#[cfg(not(feature = "coverage-model"))]
impl CoverageState {
    pub(super) fn begin(&mut self) -> Option<()> {
        None
    }

    pub(super) fn end(
        &mut self,
        _before: Option<()>,
        _result: &Result<Outcome, PanicInfo>,
        _signature: Option<&super::exec::Signature>,
        _want_lines: bool,
    ) -> Covered {
        Covered::default()
    }
}

/// The crate a type was defined in, read off its `type_name`: the first
/// path segment after any reference or pointer sigils.
#[cfg(feature = "coverage-model")]
pub(crate) fn crate_of(type_name: &str) -> &str {
    let bare = type_name
        .trim_start_matches(['&', '*', '<'])
        .trim_start_matches("mut ")
        .trim_start_matches("dyn ");
    let end = bare.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(bare.len());
    &bare[..end]
}

#[cfg(all(test, feature = "coverage-model"))]
pub(super) fn crate_of_probe_name() -> &'static str {
    let probe = |x: i32| x;
    let _ = probe(0);
    std::any::type_name_of_val(&probe)
}

impl<G, R, P> Run<G, P>
where
    G: Gen,
    G::Value: Clone + Debug,
    R: Testable,
    P: FnMut(G::Value) -> R,
{
    /// Whether coverage-guided search is on and coverage is being collected.
    pub(super) fn guided(&self) -> bool {
        #[cfg(feature = "coverage-model")]
        {
            (self.config.coverage.guided || self.exec.coverage.targets.is_some())
                && self.exec.coverage.tracker.is_some()
        }
        #[cfg(not(feature = "coverage-model"))]
        {
            false
        }
    }

    #[cfg(feature = "coverage-model")]
    /// Start collecting coverage if configured and available. Returns the
    /// process-wide coverage lock, which the caller holds for the run.
    pub(super) fn enable_coverage(&mut self) -> Option<crate::coverage::Lease> {
        let settings = &self.config.coverage;
        if !settings.enabled {
            return None;
        }
        if let Some(source) = settings.source.clone() {
            return self.enable_source(source);
        }
        if !in_process::available() {
            if settings.guided
                || settings.profraw_dir.is_some()
                || !settings.targets.is_empty()
                || settings.html.is_some()
            {
                self.report.warn("coverage_unavailable", in_process::UNAVAILABLE);
            }
            return None;
        }
        // Held from here: building the model and the tracker runs this
        // binary's own instrumented code, which would otherwise land in the
        // deltas of a run another thread is observing. Dropped on any early
        // return.
        let guard = crate::coverage::lock();
        let model = in_process::model()?;
        let property_type = std::any::type_name::<P>();
        let filter = if settings.filter.trim().is_empty() {
            crate_of(property_type).to_string()
        } else {
            settings.filter.clone()
        };
        let normalized = crate::coverage::tracker::normalize_filter(&filter);
        let own_crate = normalized == crate_of(property_type);
        let targets = self.resolve_targets(&model, &normalized, true);
        let mut extra = targets.as_ref().map(|t| t.functions()).unwrap_or_default();
        // The property's own function is tracked whichever crate it lives
        // in, so the grid can point at it; it stays out of fault
        // localization, where it could only be noise.
        let property_fns: Vec<usize> = model
            .functions()
            .iter()
            .enumerate()
            .filter(|(_, f)| crate::coverage::is_property_fn(&f.path, property_type))
            .map(|(i, _)| i)
            .collect();
        extra.extend(property_fns.iter().copied());
        let absent = targets.as_ref().map(|t| t.absent()).unwrap_or_default();
        match crate::coverage::tracker::Tracker::new(&model, &filter, &extra, absent) {
            Some(tracker) => {
                if let Some(warning) = crate::coverage::tracker::filter_warning(
                    tracker.filter(),
                    tracker.matched(),
                    own_crate,
                ) {
                    self.report.warn("coverage_filter", warning);
                }
                self.exec.coverage.targets = targets;
                if self.config.coverage.html.is_some() {
                    self.exec.coverage.grid =
                        crate::coverage::grid::Grid::new(&model, &property_fns);
                    if self.exec.coverage.grid.is_none() {
                        self.report.warn(
                            "coverage_html",
                            "the binary carries no coverage mapping, so the coverage grid cannot be written",
                        );
                    }
                }
                if self.config.locate.enabled {
                    let code_under_test: Vec<usize> = tracker
                        .selected()
                        .iter()
                        .copied()
                        .filter(|i| !property_fns.contains(i))
                        .collect();
                    self.exec.coverage.spectrum =
                        crate::coverage::locate::Spectrum::new(&model, &code_under_test);
                    if self.exec.coverage.spectrum.is_none() {
                        self.report.warn(
                            "locate_unavailable",
                            "the binary carries no coverage mapping, so failures cannot be localized",
                        );
                    }
                }
                self.exec.coverage.tracker = Some(tracker);
                self.exec.coverage.model = Some(model);
                // The test harness runs each test on a thread named after it;
                // a plain binary runs on `main` and has no sibling tests.
                let in_test_harness = std::thread::current().name().is_some_and(|n| n != "main");
                if in_test_harness
                    && std::env::var("RUST_TEST_THREADS").ok().as_deref() != Some("1")
                {
                    self.report.warn(
                        "coverage_threads",
                        "coverage is attributed per input, and other test threads running at the same time pollute it; \
                         run with RUST_TEST_THREADS=1 for exact attribution",
                    );
                }
                Some(guard)
            },
            None => {
                if let Some(warning) =
                    crate::coverage::tracker::filter_warning(&normalized, 0, own_crate)
                {
                    self.report.warn("coverage_filter", warning);
                }
                None
            },
        }
    }

    /// Start collecting coverage from `source`: no process-wide lock (unless
    /// its counters are this process's), no property functions, and a
    /// selection that follows the source's model as it grows.
    #[cfg(feature = "coverage-model")]
    fn enable_source(&mut self, source: SourceHandle) -> Option<crate::coverage::Lease> {
        source.0.start_run();
        let info = source.0.info();
        let model = source.0.model();
        let filter = crate::coverage::tracker::normalize_filter(&self.config.coverage.filter);
        let targets = self.resolve_targets(&model, &filter, false);
        let extra = targets.as_ref().map(|t| t.functions()).unwrap_or_default();
        let absent = targets.as_ref().map(|t| t.absent()).unwrap_or_default();
        let tracker = crate::coverage::tracker::Tracker::growing(&model, &filter, &extra, absent);
        let coverage = &mut self.exec.coverage;
        coverage.targets = targets;
        if self.config.coverage.html.is_some() {
            coverage.grid = crate::coverage::grid::Grid::new(&model, &[]);
        }
        if self.config.locate.enabled {
            coverage.spectrum = crate::coverage::locate::Spectrum::new(&model, tracker.selected());
        }
        source.0.select(tracker.window().clone());
        coverage.tracker = Some(tracker);
        coverage.model = Some(model);
        coverage.source = Some(source);
        (!info.out_of_process).then(crate::coverage::lock)
    }

    /// The configured coverage targets (inline and from the file), resolved
    /// against `model` and the normalized coverage `filter` (see
    /// [`Targets::resolve`](crate::coverage::targets::Targets::resolve)); with
    /// `warn`, a warning for each that matches no code.
    #[cfg(feature = "coverage-model")]
    pub(super) fn resolve_targets(
        &mut self,
        model: &Model,
        filter: &str,
        warn: bool,
    ) -> Option<crate::coverage::targets::Targets> {
        let mut targets = self.config.coverage.targets.clone();
        if let Some(path) = self.config.coverage.targets_file.clone() {
            match crate::config::load_targets(&path) {
                Ok(more) => targets.extend(more),
                Err(e) => {
                    self.report
                        .warn("coverage_targets", format!("could not read the targets file: {e}"))
                },
            }
        }
        if targets.is_empty() {
            return None;
        }
        match crate::coverage::targets::Targets::resolve(model, targets, filter) {
            Some(resolved) => {
                for target in resolved.unresolved().filter(|_| warn) {
                    self.report.warn(
                        "coverage_target",
                        format!(
                            "target {target} matches no instrumented code. Check the path, lines \
                             and coverage filter. The binary may lack this function's coverage mapping."
                        ),
                    );
                }
                Some(resolved)
            },
            None => {
                self.report.warn(
                    "coverage_targets_unavailable",
                    "the binary carries no coverage mapping, so coverage targets cannot be resolved",
                );
                None
            },
        }
    }

    /// The fault-localization ranking as it stands: the functions and
    /// regions whose coverage separates the failing inputs tested so far
    /// from the passing ones, with the failure's panic site as a prior.
    /// `None` without a failure, or without coverage (`coverage` feature,
    /// instrumented build, [`Config::locate`](crate::Config::locate) on).
    #[cfg(feature = "coverage-model")]
    pub fn suspects(&self) -> Option<crate::coverage::Locate> {
        let coverage = &self.exec.coverage;
        let model = coverage.model.as_deref()?;
        let spectrum = coverage.spectrum.as_ref().filter(|_| coverage.can_locate())?;
        let found = self.pending.as_ref()?;
        let panic = match &found.result {
            Err(info) => info.location.as_ref(),
            Ok(_) => None,
        };
        Some(spectrum.rank(model, coverage.prior(panic), self.config.locate.top))
    }

    /// Sharpen the spectrum around the minimal failing input and rank it,
    /// with the failure's panic site as a prior.
    #[cfg(feature = "coverage-model")]
    pub(super) fn localize(
        &mut self,
        minimal: &G::Value,
        size: usize,
        at: At,
        location: Option<&Location>,
    ) {
        // The last input that failed like the first was the minimal one: its
        // location is the source's prior, whatever the neighbours do.
        self.exec.coverage.prior_fixed = true;
        // Passing and failing neighbours of the minimal input sharpen the
        // spectrum where it matters.
        let neighbourhood = mix(self.report.seed, u64::MAX - 3);
        for i in 0..self.config.locate.neighbourhood as u64 {
            let mut source = Source::new(mix(neighbourhood, i), size);
            let mutant = super::panic::catch(|| self.generator.mutate(minimal, &mut source));
            if source.discarded().is_some() {
                continue; // With any panic of the code that ran on after it.
            }
            match mutant {
                Ok(mutant) => {
                    self.run_property(mutant, At { origin: "neighbourhood", ..at });
                },
                Err(info) => {
                    self.report.warn(
                        "mutator_panicked",
                        format!("the mutator {info}; the suspects are ranked without more mutants"),
                    );
                    break;
                },
            }
        }
        let coverage = &self.exec.coverage;
        if coverage.spectrum.is_some() && !coverage.can_locate() {
            self.report.warn(
                "locate_unavailable",
                "fault localization unavailable: the coverage source reports each line only the \
                 first time a run reaches it (novelty only), so no input's coverage is complete",
            );
            return;
        }
        let panic = coverage.prior(location);
        let model = coverage.model.as_deref();
        self.report.locate = coverage
            .spectrum
            .as_ref()
            .zip(model)
            .map(|(s, model)| s.rank(model, panic, self.config.locate.top));
    }

    /// What a coverage source adds to the summary: its name and kind, the
    /// inputs it lost, and the warnings that wait for the end of the run (its
    /// model may grow until then).
    #[cfg(feature = "coverage-model")]
    fn source_summary(
        &mut self,
        source: &SourceHandle,
        tracker: &crate::coverage::tracker::Tracker,
        model: &Model,
        summary: &mut crate::coverage::Summary,
    ) {
        let info = source.0.info();
        summary.source = info.name;
        summary.has_counts = info.has_counts;
        summary.novelty_only = info.novelty_only;
        let coverage = &mut self.exec.coverage;
        summary.missing = Some(coverage.missing);
        if let Some(why) = coverage.first_missing.take() {
            let missing = coverage.missing;
            self.report.warn(
                "coverage_missing",
                format!(
                    "{missing} {} no coverage, so novelty, the targets and fault localization \
                     skipped {}; the first: {why}",
                    if missing == 1 { "input has" } else { "inputs have" },
                    if missing == 1 { "it" } else { "them" },
                ),
            );
        }
        if std::mem::take(&mut self.exec.coverage.regrown) {
            self.report.warn(
                "coverage_source",
                "the coverage source's model changed other than by growing; what it reported \
                 after that is not tracked",
            );
        }
        for note in source.0.health() {
            self.report.warn("coverage_source", note);
        }
        if model.functions().is_empty() {
            self.report.warn(
                "coverage_source",
                format!("the coverage source ({}) reported no code", summary.source),
            );
        } else if let Some(warning) =
            crate::coverage::tracker::filter_warning(tracker.filter(), tracker.matched(), false)
                .filter(|_| !tracker.filter().is_empty())
        {
            self.report.warn("coverage_filter", warning);
        }
        if let Some(targets) = &self.exec.coverage.targets {
            let unresolved: Vec<String> = targets.unresolved().map(|t| t.to_string()).collect();
            for target in unresolved {
                self.report.warn(
                    "coverage_target",
                    format!(
                        "target {target} matches no code the coverage source reported; check \
                         the path and lines"
                    ),
                );
            }
        }
    }

    /// The coverage part of the report: the summary with its targets and
    /// warnings, the coverage grid page and the profile.
    #[cfg(feature = "coverage-model")]
    pub(super) fn finish_coverage(&mut self) {
        let source = self.exec.coverage.source.clone();
        if let Some(source) = &source {
            let outside = source.0.end_run();
            self.exec.coverage.credit_run(&outside);
        }
        if let (Some(tracker), Some(model)) =
            (self.exec.coverage.tracker.take(), self.exec.coverage.model.clone())
        {
            let mut summary = tracker.summary(&model);
            if let Some(source) = &source {
                self.source_summary(source, &tracker, &model, &mut summary);
            }
            if let Some(targets) = self.exec.coverage.targets.take() {
                summary.targets = targets.outcomes();
                for outcome in &summary.targets {
                    if outcome.functions.is_empty() || outcome.hits > 0 || outcome.outside {
                        continue;
                    }
                    let function = outcome.functions.join(", ");
                    let how = if outcome.function_inputs == 0 {
                        format!("`{function}` was never entered")
                    } else {
                        format!(
                            "`{function}` was entered by {} inputs that took other branches",
                            outcome.function_inputs
                        )
                    };
                    self.report.warn(
                        "coverage_target_missed",
                        format!("target {} was never reached: {how}", outcome.target),
                    );
                }
            }
            if summary.inputs >= 100 && !summary.partial.is_empty() {
                let since = summary.inputs - 1 - summary.last_novelty_at;
                let missed: usize = summary.partial.iter().map(|(_, hit, total)| total - hit).sum();
                if since > (summary.inputs / 4).max(100) {
                    self.report.warn(
                        "coverage_plateau",
                        format!(
                            "coverage{} last grew at input {} and {missed} {} in the functions it \
                             reaches never hit; the generator may be too narrow",
                            if summary.filter.is_empty() {
                                String::new()
                            } else {
                                format!(" of `{}`", summary.filter)
                            },
                            summary.last_novelty_at,
                            if missed == 1 { "counter was" } else { "counters were" }
                        ),
                    );
                }
            }
            if let (Some(grid), Some(dir)) =
                (self.exec.coverage.grid.take(), self.config.coverage.html.as_ref())
            {
                let samples: Vec<(String, String, usize)> = self
                    .report
                    .samples
                    .iter()
                    .map(|s| (s.debug.clone(), s.origin.to_string(), s.size))
                    .collect();
                let text = |path: &str| {
                    match &source {
                        Some(source) => source.0.source_text(path),
                        None => crate::coverage::grid::compiled_source(path),
                    }
                };
                let html = grid.render(
                    &model,
                    (tracker.selected(), tracker.absent()),
                    &crate::coverage::grid::Facts {
                        property: &self.report.name,
                        seed: self.report.seed,
                        tests: self.report.tests,
                        filter: &summary.filter,
                        inputs: summary.inputs,
                        source: &summary.source,
                        has_counts: summary.has_counts,
                        novelty_only: summary.novelty_only,
                    },
                    &summary.targets,
                    &samples,
                    &text,
                );
                match crate::write_named(dir, &self.report.name, "html", html.as_bytes()) {
                    Ok(path) => self.report.coverage_html = Some(path),
                    Err(e) => {
                        self.report.warn(
                            "coverage_html",
                            format!(
                                "could not write the coverage grid under {}: {e}",
                                dir.display()
                            ),
                        )
                    },
                }
            }
            self.report.coverage = Some(summary);
        }
        #[cfg(feature = "coverage")]
        if let Some(dir) = &self.config.coverage.profraw_dir
            && crate::coverage::available()
        {
            match in_process::write_profraw(dir, &self.report.name) {
                Ok(path) => self.report.profraw = Some(path),
                Err(e) => {
                    self.report.warn(
                        "profraw",
                        format!("could not write profraw to {}: {e}", dir.display()),
                    )
                },
            }
        }
    }
}
