// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Coverage sources: where a run's per-input coverage comes from when it is
//! not this binary's own counters.
//!
//! A [`CoverageSource`] hands the runner a [`Model`] and, for each input, the
//! [`Delta`] of what it ran. Set one with
//! [`Config::coverage_source`](crate::Config::coverage_source); a worker
//! driven by [`ephyra::worker`](crate::worker) gives one with
//! `Worker::coverage_source`. The tracker, the targets, fault localization and
//! the grid then read it exactly as they read in-process coverage.
//!
//! # What the runner calls, and when
//!
//! - [`start_run`](CoverageSource::start_run) once, when the run starts.
//! - [`begin_case`](CoverageSource::begin_case) before every input the runner
//!   runs the property on, and [`end_case`](CoverageSource::end_case) after it.
//!   Not every call of the property is bracketed: the runner reruns a failing
//!   input to see that it is not flaky, and a hand-written loop can call the
//!   worker itself. What a source learns between `end_case` and the next
//!   `begin_case` belongs to no input: `begin_case` returns it, and the run is
//!   credited with it (its lines count as reached in the summary and the grid)
//!   but no input is (no novelty, no target hit, no fault-localization row).
//! - [`select`](CoverageSource::select) with the counters the run reads, when it
//!   starts and whenever its selection grows.
//! - [`end_run`](CoverageSource::end_run) once, when the run ends, for what
//!   came after the last input.
//! - [`model`](CoverageSource::model) whenever the runner wants to know
//!   whether the model grew. A model may only grow: functions are appended,
//!   with counters after every existing one, so that a model taken earlier is
//!   a prefix of a later one ([`LineTable`](super::LineTable) builds such
//!   models). A model that changed otherwise is ignored, with a warning.
//!
//! An input whose coverage was lost (its worker was killed on a timeout, say)
//! is [`CaseCoverage::Missing`], not an empty delta: novelty, the targets, the
//! grid and fault localization skip it, and the report counts it.

use std::{
    ops::Range,
    sync::Arc,
};

use super::model::{
    Delta,
    Model,
};

/// What a coverage source is, as the report names it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceInfo {
    /// The name the report shows, with the granularity: `python (lines)`.
    pub name: String,
    /// Whether hit counts mean anything; `false` for a source that only
    /// says whether a counter was hit (every count is then 1).
    pub has_counts: bool,
    /// Whether each counter is reported only the first time a run hits it:
    /// novelty and the summary work, but per-input counts (of a target, of
    /// a line in the grid) and fault localization do not.
    pub novelty_only: bool,
    /// Whether the counters live in another process: then the runner takes
    /// no process-wide coverage lock and gives no test-threads warning.
    pub out_of_process: bool,
}

impl SourceInfo {
    /// A source named `name`, with counts, per input, out of process.
    pub fn new(name: impl Into<String>) -> Self {
        SourceInfo {
            name: name.into(),
            has_counts: true,
            novelty_only: false,
            out_of_process: true,
        }
    }

    /// Set [`has_counts`](Self::has_counts).
    pub fn has_counts(mut self, has_counts: bool) -> Self {
        self.has_counts = has_counts;
        self
    }

    /// Set [`novelty_only`](Self::novelty_only).
    pub fn novelty_only(mut self, novelty_only: bool) -> Self {
        self.novelty_only = novelty_only;
        self
    }

    /// Set [`out_of_process`](Self::out_of_process).
    pub fn out_of_process(mut self, out_of_process: bool) -> Self {
        self.out_of_process = out_of_process;
        self
    }
}

/// The coverage of one input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaseCoverage {
    /// The counters the input hit, in the counter space of the source's
    /// model.
    Hits(Delta),
    /// The input's coverage was lost, for this reason (a worker killed on a
    /// timeout, coverage the worker reported wrongly).
    Missing(String),
}

/// Where a run's per-input coverage comes from. See the [module
/// documentation](self) for when the runner calls what. Methods take `&self`:
/// a source shares its state with whatever feeds it (a worker, typically, on
/// the property's thread), behind a lock of its own.
pub trait CoverageSource: Send + Sync {
    /// What the source is, for the report. Read when the run ends too, so a
    /// source may learn it from what it was fed.
    fn info(&self) -> SourceInfo;

    /// The model as it stands; it may only grow.
    fn model(&self) -> Arc<Model>;

    /// A run starts: drop whatever is pending. The model persists.
    fn start_run(&self);

    /// An input starts. Returns what was reported since the last input ended
    /// (or the run started): coverage of calls the runner did not bracket,
    /// which belongs to the run, never to an input. None of it may appear in
    /// the next [`end_case`](Self::end_case).
    fn begin_case(&self) -> Delta;

    /// The input ended: what it hit, or why its coverage is missing.
    fn end_case(&self) -> CaseCoverage;

    /// The counters the run reads, called when the run starts and whenever its
    /// selection grows: deltas are used only inside `window`, so a source that
    /// pays for every counter it reads (the files of an LLVM child) may read
    /// only those. By default ignored.
    fn select(&self, window: Range<usize>) {
        let _ = window;
    }

    /// The run ends: what was reported since the last input ended, as
    /// [`begin_case`](Self::begin_case) returns it. By default, `begin_case`.
    fn end_run(&self) -> Delta {
        self.begin_case()
    }

    /// Where the input that ended last failed, as `(file, line)`, when the
    /// source knows: fault localization's prior, in place of the panic site
    /// (which, for a worker, is the driver's). Default none.
    fn failure_location(&self) -> Option<(String, u32)> {
        None
    }

    /// The text of `file`, a file named by the model, for the coverage grid;
    /// `None` (the default) shows the file's name without its contents.
    fn source_text(&self, file: &str) -> Option<String> {
        let _ = file;
        None
    }

    /// Problems the source had since the run started, for the report's
    /// health warnings (`coverage_source`). Default none.
    fn health(&self) -> Vec<String> {
        Vec::new()
    }
}
