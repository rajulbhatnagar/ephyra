// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Coverage targets, described under "Targets" in the [module docs](super).

use std::collections::{
    BTreeMap,
    BTreeSet,
};

use crate::config::CoverageTarget;

use super::{
    locate::same_file,
    model::{
        Delta,
        Kind,
        Model,
    },
};

/// What happened to one coverage target over the run.
#[derive(Clone, Debug, PartialEq, Eq)]
#[derive(serde::Serialize)]
pub struct TargetOutcome {
    /// The target as configured.
    pub target: CoverageTarget,
    /// Functions whose code lies in the target; empty when it matched no
    /// instrumented code.
    pub functions: Vec<String>,
    /// Inputs that executed a line inside the target.
    pub hits: u64,
    /// The observed-input index at which the target was first hit.
    pub first_hit_at: Option<u64>,
    /// Inputs that entered any of the target's functions.
    pub function_inputs: u64,
    /// Whether a call outside the inputs (one the runner did not bracket, such
    /// as its rerun of a failing input) executed a line inside the target.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outside: bool,
}

struct State {
    outcome: TargetOutcome,
    /// (function index, file index, line) triples to check for each input.
    /// Only functions with counters can hit a target.
    lines: Vec<(usize, usize, u32)>,
}

/// The configured targets, resolved against a model's source map.
pub(crate) struct Targets {
    states: Vec<State>,
    /// Function index to the targets it belongs to.
    by_function: BTreeMap<usize, Vec<usize>>,
    /// Functions without code in the binary that own target lines, as
    /// indices of the model (see [`Model::function`]).
    absent: Vec<usize>,
    /// The normalized coverage filter, whose crate those are of.
    filter: String,
}

impl Targets {
    /// Resolve targets to lines and functions of `model`; `None` when it
    /// has no source map. A function without code in the binary counts only
    /// when it is of the crate of the normalized `filter`: a target's file is
    /// matched by the end of its path, and every dependency has a
    /// `src/lib.rs`.
    pub fn resolve(model: &Model, targets: Vec<CoverageTarget>, filter: &str) -> Option<Targets> {
        model.map()?;
        let states = targets
            .into_iter()
            .map(|target| {
                State {
                    outcome: TargetOutcome {
                        target,
                        functions: Vec::new(),
                        hits: 0,
                        first_hit_at: None,
                        function_inputs: 0,
                        outside: false,
                    },
                    lines: Vec::new(),
                }
            })
            .collect();
        let mut targets = Targets {
            states,
            by_function: BTreeMap::new(),
            absent: Vec::new(),
            filter: filter.to_string(),
        };
        targets.grow(model, 0);
        targets.gain_absent(model);
        Some(targets)
    }

    /// The functions of `model` without code in the binary that own target
    /// lines, found once it has any: a source's model gains them when it is
    /// first built, and grows no further in place once it has them.
    pub fn gain_absent(&mut self, model: &Model) -> Vec<usize> {
        if self.absent.is_empty() {
            self.absent = self.owners_without_code(model);
        }
        self.absent.clone()
    }

    /// The functions of `model` without code in the binary, of the crate of
    /// the filter, that own target lines; each target names them after its
    /// functions with code.
    fn owners_without_code(&mut self, model: &Model) -> Vec<usize> {
        let Some(mapping) = model.map() else {
            return Vec::new();
        };
        let absent_in_crate = model.absent_in(&self.filter);
        let mut owners = BTreeSet::new();
        for state in &mut self.states {
            let target = &state.outcome.target;
            let files: Vec<usize> = mapping
                .files()
                .iter()
                .enumerate()
                .filter(|(_, f)| same_file(f, &target.file))
                .map(|(i, _)| i)
                .collect();
            let range = target.begin_line..=target.end_line;
            if files.is_empty() || range.is_empty() {
                continue;
            }
            for &fi in &absent_in_crate {
                let Some(mapped) = model.mapped(fi) else {
                    continue;
                };
                let overlaps = mapped.regions.iter().any(|region| {
                    matches!(region.kind, Kind::Code | Kind::Branch)
                        && files.contains(&region.file)
                        && region.start_line <= *range.end()
                        && *range.start() <= region.end_line
                });
                if overlaps {
                    state.outcome.functions.push(model.function(fi).name.clone());
                    owners.insert(fi);
                }
            }
        }
        owners.into_iter().collect()
    }

    /// Resolve the targets against the functions of `model` from index `from`
    /// on, which it gained since they were last resolved; returns the
    /// functions that now own target lines.
    pub fn grow(&mut self, model: &Model, from: usize) -> Vec<usize> {
        let Some(mapping) = model.map() else {
            return Vec::new();
        };
        let all = model.functions();
        let mut owners = BTreeSet::new();
        for (si, state) in self.states.iter_mut().enumerate() {
            let target = &state.outcome.target;
            let files: Vec<usize> = mapping
                .files()
                .iter()
                .enumerate()
                .filter(|(_, f)| same_file(f, &target.file))
                .map(|(i, _)| i)
                .collect();
            let range = target.begin_line..=target.end_line;
            if files.is_empty() || range.is_empty() {
                continue;
            }
            for (fi, function) in all.iter().enumerate().skip(from) {
                let Some(mapped) = model.mapped(fi) else {
                    continue;
                };
                let overlaps = mapped.regions.iter().any(|region| {
                    matches!(region.kind, Kind::Code | Kind::Branch)
                        && files.contains(&region.file)
                        && region.start_line <= *range.end()
                        && *range.start() <= region.end_line
                });
                if !overlaps {
                    continue;
                }
                // The lines of the target this function owns; a nested closure
                // is a separate function with its own regions.
                let mut any = false;
                for ((file, line), _) in mapped.line_counts(&[]) {
                    if files.contains(&file) && range.contains(&line) {
                        state.lines.push((fi, file, line));
                        any = true;
                    }
                }
                if any {
                    state.outcome.functions.push(function.name.clone());
                    self.by_function.entry(fi).or_default().push(si);
                    owners.insert(fi);
                }
            }
        }
        owners.into_iter().collect()
    }

    /// The functions with code in the binary that own target lines, for the
    /// tracked set.
    pub fn functions(&self) -> Vec<usize> {
        self.by_function.keys().copied().collect()
    }

    /// The functions without code in the binary that own target lines, as
    /// indices of the model they were resolved on.
    pub fn absent(&self) -> &[usize] {
        &self.absent
    }

    /// The targets that matched no instrumented code.
    pub fn unresolved(&self) -> impl Iterator<Item = &CoverageTarget> + '_ {
        self.states.iter().filter(|s| s.outcome.functions.is_empty()).map(|s| &s.outcome.target)
    }

    /// Note an input; returns whether it hit a target line. `model` is the
    /// one the targets were resolved against.
    pub fn observe(&mut self, model: &Model, delta: &Delta, input: u64) -> bool {
        let all = model.functions();
        let mut entered: BTreeSet<usize> = BTreeSet::new();
        let mut hit: BTreeSet<usize> = BTreeSet::new();
        let mut values = Vec::new();
        for (&fi, owners) in &self.by_function {
            if !delta.fill(&all[fi].counters, &mut values) {
                continue;
            }
            let Some(mapped) = model.mapped(fi) else {
                continue;
            };
            let counts = mapped.line_counts(&values);
            for &si in owners {
                entered.insert(si);
                let reached = self.states[si].lines.iter().any(|&(f, file, line)| {
                    f == fi && counts.get(&(file, line)).is_some_and(|c| *c > 0)
                });
                if reached {
                    hit.insert(si);
                }
            }
        }
        for si in entered {
            self.states[si].outcome.function_inputs += 1;
        }
        for &si in &hit {
            let outcome = &mut self.states[si].outcome;
            outcome.hits += 1;
            outcome.first_hit_at.get_or_insert(input);
        }
        !hit.is_empty()
    }

    /// Credit the run, not an input, with `delta`: a target it reaches is marked
    /// as reached outside the inputs.
    pub fn credit_run(&mut self, model: &Model, delta: &Delta) {
        let all = model.functions();
        let mut values = Vec::new();
        for (&fi, owners) in &self.by_function {
            if !delta.fill(&all[fi].counters, &mut values) {
                continue;
            }
            let Some(mapped) = model.mapped(fi) else {
                continue;
            };
            let counts = mapped.line_counts(&values);
            for &si in owners {
                let state = &mut self.states[si];
                state.outcome.outside |= state.lines.iter().any(|&(f, file, line)| {
                    f == fi && counts.get(&(file, line)).is_some_and(|c| *c > 0)
                });
            }
        }
    }

    /// The outcome of every target.
    pub fn outcomes(self) -> Vec<TargetOutcome> {
        self.states.into_iter().map(|s| s.outcome).collect()
    }
}
