// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Per-run coverage bookkeeping: which counters each input touched, what
//! was new, and the summary that goes into the report.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    ops::Range,
};

use crate::report::{
    Series,
    joined,
};

use super::model::{
    Delta,
    Function,
    Model,
};

/// AFL-style hit-count classes: a counter that went from "hit 3 times" to
/// "hit 30 times" in one input counts as new coverage once.
fn bucket(count: u64) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4..=7 => 4,
        8..=15 => 5,
        16..=31 => 6,
        32..=127 => 7,
        _ => 8,
    }
}

/// Tracks coverage over the inputs of one run.
pub(crate) struct Tracker {
    /// Counter range covering the selected functions.
    window: Range<usize>,
    /// Indices into [`Model::functions`] of the selected functions.
    selected: Vec<usize>,
    /// The selected functions without code in the binary, as indices of the
    /// model (see [`Model::function`]).
    absent: Vec<usize>,
    /// Highest hit-count bucket seen per canonical counter in the window.
    virgin: Vec<u8>,
    /// How many inputs touched each counter in the window.
    touched_by: Vec<u32>,
    /// Inputs observed.
    inputs: u64,
    /// Inputs that revealed new coverage.
    novel_inputs: u64,
    /// The input index (0-based, over observed inputs) at which coverage last grew.
    last_novelty_at: u64,
    /// Name prefix used to select functions (normalized), for the report.
    filter: String,
    /// Functions the filter itself selected, without the extras.
    matched: usize,
    /// Whether each window slot belongs to a selected function.
    selected_mask: Vec<bool>,
    /// Per window slot, the slot that stands for it: copies of one
    /// identity's counter share the first copy's, so they count once, as
    /// in [`Tracker::summary`].
    canonical: Vec<usize>,
    /// Whether each canonical slot has been hit.
    canonical_hit: Vec<bool>,
    /// Selected counters hit so far, copies counted once.
    hit_so_far: usize,
    /// (inputs observed, counters hit) whenever coverage grew.
    growth: Series,
}

/// What one input did.
pub(crate) struct Observation {
    /// The counters the input incremented.
    pub delta: Delta,
    /// How many counters, or hit-count classes, it reached for the first
    /// time in this run; nonzero means the input was novel.
    pub novelty: u32,
}

impl Tracker {
    /// Track the functions whose demangled names start with `filter`
    /// (`crate`, `crate::module` or `crate::Type`; see [`normalize_filter`]),
    /// or every function except ephyra's own when `filter` is empty, plus
    /// `extra` (indices into [`Model::functions`]) and `extra_absent`
    /// (functions of `model` without code in the binary, see
    /// [`Model::function`]), for coverage targets, among the functions of
    /// `model`. `None` when nothing is selected.
    pub fn new(
        model: &Model,
        filter: &str,
        extra: &[usize],
        extra_absent: &[usize],
    ) -> Option<Tracker> {
        let filter = normalize_filter(filter);
        let functions = model.functions();
        let wanted = |f: &Function| {
            if filter.is_empty() { !is_own(&f.path) } else { matches(&f.path, &filter) }
        };
        let mut selected: Vec<usize> =
            functions.iter().enumerate().filter(|(_, f)| wanted(f)).map(|(i, _)| i).collect();
        let mut absent: Vec<usize> =
            model.absent_in(&filter).into_iter().filter(|&i| wanted(model.function(i))).collect();
        let matched = selected.len() + absent.len();
        selected.extend(extra.iter().copied().filter(|i| *i < functions.len()));
        selected.sort_unstable();
        selected.dedup();
        // Targets select distinct functions from the same crate.
        absent.extend(extra_absent.iter().copied().filter(|&i| !wanted(model.function(i))));
        if selected.is_empty() && absent.is_empty() {
            return None;
        }
        let lo = selected.iter().map(|&i| functions[i].counters.start).min().unwrap_or(0);
        let hi = selected.iter().map(|&i| functions[i].counters.end).max().unwrap_or(0);
        let width = hi - lo;
        let mut selected_mask = vec![false; width];
        for &i in &selected {
            for c in functions[i].counters.clone() {
                selected_mask[c - lo] = true;
            }
        }
        let canonical = canonical_slots(
            selected.iter().map(|&i| {
                let f = &functions[i];
                (Identity::of(f, i), f.counters.start - lo..f.counters.end - lo)
            }),
            width,
        );
        Some(Tracker {
            window: lo..hi,
            selected,
            absent,
            virgin: vec![0; width],
            touched_by: vec![0; width],
            inputs: 0,
            novel_inputs: 0,
            last_novelty_at: 0,
            filter,
            matched,
            selected_mask,
            canonical,
            canonical_hit: vec![false; width],
            hit_so_far: 0,
            growth: Series::default(),
        })
    }

    /// Indices into [`Model::functions`] of the selected functions with code
    /// in the binary.
    pub fn selected(&self) -> &[usize] {
        &self.selected
    }

    /// The selected functions without code in the binary, as indices of the
    /// model (see [`Model::function`]).
    pub fn absent(&self) -> &[usize] {
        &self.absent
    }

    /// The normalized filter.
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// How many functions the filter itself selected, with or without code in
    /// the binary, not counting the coverage targets' and the property's own
    /// functions.
    pub fn matched(&self) -> usize {
        self.matched
    }

    /// Inputs observed so far.
    pub fn inputs(&self) -> u64 {
        self.inputs
    }

    /// The counter range covering the selected functions: the counters an
    /// input's delta needs to be read over.
    pub fn window(&self) -> &Range<usize> {
        &self.window
    }

    /// Record what an input did: `delta`, read over [`window`](Tracker::window).
    pub fn observe(&mut self, delta: Delta) -> Observation {
        let mut novelty = 0u32;
        let mut grew = false;
        for &(index, count) in delta.hits() {
            let slot = index - self.window.start;
            // The window is one contiguous range, so it also holds counters
            // of whatever the linker placed between the selected functions;
            // those are bystanders and count for nothing, or novelty would
            // depend on the binary's layout.
            if !self.selected_mask[slot] {
                continue;
            }
            let canonical = self.canonical[slot];
            if !self.canonical_hit[canonical] {
                self.canonical_hit[canonical] = true;
                self.hit_so_far += 1;
                grew = true;
            }
            self.touched_by[slot] += 1;
            // Copies of a counter share one hit-count class too, so an
            // input that reaches only another copy is not novel.
            let class = bucket(count);
            if class > self.virgin[canonical] {
                self.virgin[canonical] = class;
                novelty += 1;
            }
        }
        if novelty > 0 {
            self.novel_inputs += 1;
            self.last_novelty_at = self.inputs;
        }
        self.inputs += 1;
        if grew {
            self.growth.push(self.inputs, self.hit_so_far as u64);
        }
        Observation { delta, novelty }
    }

    /// Summary for the report; `model` is the one the tracker was made from.
    /// Functions are counted by identity (for the in-process reader,
    /// `name_ref` and `func_hash`), never by how their names read. A
    /// function compiled into several codegen units has a copy of its
    /// counters in each, laid out alike; a counter counts once, as hit when
    /// any copy's was, in the function's figures and the totals alike.
    /// Functions that read alike (copies of a Rust function under different
    /// identities) are listed once among the unreached.
    pub fn summary(&self, model: &Model) -> Summary {
        let all = model.functions();
        // Per identity: its name, and per counter whether a copy's was hit.
        let mut functions: BTreeMap<Identity, (&str, Vec<bool>)> = BTreeMap::new();
        for &i in &self.selected {
            let f = &all[i];
            let hits: Vec<bool> =
                f.counters.clone().map(|c| self.touched_by[c - self.window.start] > 0).collect();
            let (_, merged) = functions.entry(Identity::of(f, i)).or_insert((&f.name, Vec::new()));
            if merged.len() < hits.len() {
                merged.resize(hits.len(), false);
            }
            for (m, h) in merged.iter_mut().zip(hits) {
                *m |= h;
            }
        }
        // Functions without code in the binary have no copies, and no input
        // reached them.
        let mut unreached: Vec<String> =
            self.absent.iter().map(|&i| model.function(i).name.clone()).collect();
        let mut partial = Vec::new();
        let (mut reached, mut counters_hit, mut counters_total) = (0, 0, 0);
        for (name, merged) in functions.values() {
            let (name, hit, total) = (*name, merged.iter().filter(|h| **h).count(), merged.len());
            counters_hit += hit;
            counters_total += total;
            if hit == 0 {
                unreached.push(name.to_string());
            } else {
                reached += 1;
                if hit < total {
                    partial.push((name.to_string(), hit, total));
                }
            }
        }
        unreached.sort();
        unreached.dedup();
        partial.sort_by(|a, b| (b.2 - b.1).cmp(&(a.2 - a.1)).then_with(|| a.0.cmp(&b.0)));
        Summary {
            filter: self.filter.clone(),
            functions_reached: reached,
            functions_total: functions.len() + self.absent.len(),
            counters_hit,
            counters_total,
            inputs: self.inputs,
            novel_inputs: self.novel_inputs,
            last_novelty_at: self.last_novelty_at,
            unreached,
            partial,
            growth: self.growth.clone(),
            targets: Vec::new(),
        }
    }
}

/// What a function is counted as: the key its copies share, or its own
/// index in the model when it has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Identity {
    Shared(u64, u64),
    Own(usize),
}

impl Identity {
    /// The identity of `function`, the model's function `index`.
    fn of(function: &Function, index: usize) -> Identity {
        function.key.map_or(Identity::Own(index), |(a, b)| Identity::Shared(a, b))
    }
}

/// Per slot of a window `width` wide, the slot that stands for it, given
/// each selected function's identity and slots: the `k`th counter of every
/// copy of one identity maps to the `k`th slot of the first copy that has
/// one, as [`Tracker::summary`] merges them.
fn canonical_slots(
    functions: impl Iterator<Item = (Identity, Range<usize>)>,
    width: usize,
) -> Vec<usize> {
    let mut canonical: Vec<usize> = (0..width).collect();
    let mut first: BTreeMap<Identity, Vec<usize>> = BTreeMap::new();
    for (identity, slots) in functions {
        let seen = first.entry(identity).or_default();
        for (k, slot) in slots.enumerate() {
            if k == seen.len() {
                seen.push(slot);
            }
            canonical[slot] = seen[k];
        }
    }
    canonical
}

/// Coverage of one run, as reported.
#[derive(Clone, Debug, PartialEq, Eq)]
#[derive(serde::Serialize)]
pub struct Summary {
    /// The function-name prefix that was tracked (empty: everything but ephyra).
    pub filter: String,
    /// Selected functions reached by at least one input.
    pub functions_reached: usize,
    /// Selected functions, including those that nothing calls, which have no
    /// code in the binary. From a separate test crate, some of those can be
    /// missing (see the [module docs](crate::coverage)).
    pub functions_total: usize,
    /// Counters (regions) hit by at least one input.
    pub counters_hit: usize,
    /// Counters (regions) in the selected functions with code in the binary.
    pub counters_total: usize,
    /// Inputs observed.
    pub inputs: u64,
    /// Inputs that revealed new coverage.
    pub novel_inputs: u64,
    /// The observed-input index at which coverage last grew.
    pub last_novelty_at: u64,
    /// The names of the selected functions no input reached, each once:
    /// Rust functions that read alike are one entry, so there can be fewer
    /// entries than unreached functions.
    pub unreached: Vec<String>,
    /// Reached functions with counters no input hit, as (name, hit, total),
    /// most missed first: the branches the generator does not exercise.
    pub partial: Vec<(String, usize, usize)>,
    /// Counters hit (y, counted as in `counters_hit`) after each number of
    /// inputs (x), recorded whenever coverage grew: a curve that flattens
    /// early means the generator has stopped reaching new code.
    pub growth: Series,
    /// The coverage targets and what happened to them.
    pub targets: Vec<super::targets::TargetOutcome>,
}

impl Summary {
    /// The coverage lines of the text report.
    pub(crate) fn write_report(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "  coverage: {} of {} functions{} reached, {} of {} counters",
            self.functions_reached,
            self.functions_total,
            if self.filter.is_empty() { String::new() } else { format!(" in `{}`", self.filter) },
            self.counters_hit,
            self.counters_total
        )?;
        if !self.unreached.is_empty() {
            writeln!(f, "  never reached: {}", joined(self.unreached.iter().cloned(), 5))?;
        }
        for outcome in &self.targets {
            let what = if outcome.functions.is_empty() {
                "matches no instrumented code".to_string()
            } else if outcome.hits == 0 {
                format!(
                    "never reached; `{}` entered by {} inputs",
                    outcome.functions.join(", "),
                    outcome.function_inputs
                )
            } else {
                format!(
                    "hit by {} inputs (first at input {})",
                    outcome.hits,
                    outcome.first_hit_at.unwrap_or(0)
                )
            };
            writeln!(f, "  target {}: {what}", outcome.target)?;
        }
        if !self.partial.is_empty() {
            let partial =
                self.partial.iter().map(|(name, hit, total)| format!("{name} {hit}/{total}"));
            writeln!(f, "  partly covered: {}", joined(partial, 5))?;
        }
        Ok(())
    }
}

fn is_own(name: &str) -> bool {
    let bare = normalize_name(name);
    bare.starts_with("ephyra::") || bare.starts_with("ephyra_macros::")
}

/// The filter as matched: surrounding whitespace, a leading `<` and a
/// trailing `>` trimmed, and `>::` read as `::`, so the way a method's name
/// demangles (`<my_crate::Type>::method`) and partial copies of it
/// (`<my_crate::Type`, `<my_crate::Type>`) mean `my_crate::Type::method` and
/// `my_crate::Type`.
pub(crate) fn normalize_filter(filter: &str) -> String {
    let filter = filter.trim();
    // Keep the closing bracket of a function's generic arguments.
    let filter = if filter.contains("::<") { filter } else { filter.trim_end_matches('>') };
    normalize_name(filter).into_owned()
}

/// A demangled name as matched: leading `<`s trimmed and `>::` read as
/// `::`, the way [`normalize_filter`] reads a filter, so
/// `<my_crate::Type>::method` is `my_crate::Type::method`. A trait method
/// that nothing instantiates, `<_ as my_crate::Trait>::method`, is under its
/// trait.
fn normalize_name(name: &str) -> Cow<'_, str> {
    let bare = name.trim_start_matches('<');
    let bare = bare.strip_prefix("_ as ").unwrap_or(bare);
    let (path, args) = bare.split_at(bare.find("::<").unwrap_or(bare.len()));
    if path.contains(">::") {
        Cow::Owned(path.replace(">::", "::") + args)
    } else {
        Cow::Borrowed(bare)
    }
}

/// Whether `name` is `prefix` or lies under it: the prefix must end at a
/// path boundary (`::`), at the type's generic arguments (`<`), or before
/// ` as Trait` in a trait method's name, so `my_crate` never matches
/// `my_crate_other::f`.
fn matches(name: &str, prefix: &str) -> bool {
    let name = normalize_name(name);
    let Some(rest) = name.strip_prefix(prefix) else { return false };
    rest.is_empty() || rest.starts_with("::") || rest.starts_with('<') || rest.starts_with(" as ")
}

/// A crate-level filter selecting fewer functions than this is almost
/// surely the wrong crate (or the test crate itself): real code under test
/// has more. Module and type filters are narrow by choice and exempt.
const FEW_FUNCTIONS: usize = 5;

/// The `coverage_filter` health warning for a filter that selected
/// `matched` functions, if it deserves one. `own_crate`: the filter is the
/// crate the property is defined in, as the defaults choose.
pub(crate) fn filter_warning(filter: &str, matched: usize, own_crate: bool) -> Option<String> {
    let what = if matched == 0 {
        "matches no instrumented functions".to_string()
    } else if !filter.is_empty() && !filter.contains("::") && matched < FEW_FUNCTIONS {
        format!("selects only {matched} {}", if matched == 1 { "function" } else { "functions" })
    } else {
        return None;
    };
    let own = if own_crate {
        ", and it is the crate the property is defined in, so a separate test crate covers only itself"
    } else {
        ""
    };
    Some(format!(
        "the coverage filter `{filter}` {what}{own}; point it at the code under test with \
         EPHYRA_COVERAGE_FILTER=<crate> or `config.coverage.filter = \"<crate>\"`, as `crate` or \
         `crate::module` (the default is the test's own package)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_monotone_classes() {
        let classes: Vec<u8> = [0u64, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 127, 128, 10_000]
            .iter()
            .map(|&c| bucket(c))
            .collect();
        assert_eq!(classes, vec![0, 1, 2, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8]);
    }

    #[test]
    fn name_matching() {
        assert!(matches("my_crate::a::b", "my_crate"));
        assert!(matches("<my_crate::T as Trait>::f", "my_crate"));
        assert!(!matches("my_crate_other::a", "my_crate"));
        assert!(is_own("ephyra::runner::check"));
        assert!(!is_own("crabby::x"));
    }

    /// Match `name` against `filter` as the tracker does.
    fn selects(filter: &str, name: &str) -> bool {
        matches(name, &normalize_filter(filter))
    }

    #[test]
    fn a_crate_filter_selects_free_functions_and_methods() {
        for name in [
            "sqlparser::parse",
            "sqlparser::parser::Parser::new",
            "<sqlparser::parser::Parser>::parse_select",
            "<sqlparser::parser::Parser as core::fmt::Debug>::fmt",
            "<sqlparser::ast::Expr<u8>>::span",
        ] {
            assert!(selects("sqlparser", name), "{name}");
            assert!(selects(" sqlparser\n", name), "{name}");
        }
    }

    #[test]
    fn a_crate_filter_has_no_false_prefix_matches() {
        assert!(!selects("sqlparser", "sqlparser_ephyra::props::roundtrip"));
        assert!(!selects("sqlparser", "<sqlparser_ephyra::Gen>::generate"));
        assert!(!selects("sqlparser::parser", "sqlparser::parser_utils::f"));
        assert!(!selects("sqlparser::parser::Parser", "<sqlparser::parser::ParserError>::fmt"));
        assert!(!selects("sqlparser", "<core::option::Option<sqlparser::ast::Expr>>::map"));
    }

    #[test]
    fn module_and_type_filters_in_any_spelling() {
        let method = "<sqlparser::parser::Parser>::parse_select";
        let trait_method = "<sqlparser::parser::Parser as core::fmt::Debug>::fmt";
        for filter in [
            "sqlparser::parser",
            "sqlparser::parser::Parser",
            "<sqlparser::parser::Parser>",
            "<sqlparser::parser::Parser",
            "sqlparser::parser::Parser>",
        ] {
            assert!(selects(filter, method), "{filter}");
            assert!(selects(filter, trait_method), "{filter}");
            assert!(!selects(filter, "sqlparser::tokenizer::Tokenizer::new"), "{filter}");
        }
        for filter in [
            "<sqlparser::parser::Parser>::parse_select",
            "sqlparser::parser::Parser>::parse_select",
            "sqlparser::parser::Parser::parse_select",
        ] {
            assert!(selects(filter, method), "{filter}");
            assert!(selects(filter, "sqlparser::parser::Parser::parse_select"), "{filter}");
            assert!(!selects(filter, "<sqlparser::parser::Parser>::parse_selection"), "{filter}");
        }
        assert_eq!(normalize_filter("<a::B>::c"), "a::B::c");
        assert_eq!(normalize_filter("  a::b "), "a::b");
    }

    #[test]
    fn filter_warnings() {
        let none = filter_warning("sqlparser", 0, false).expect("a warning");
        assert!(none.contains("`sqlparser` matches no instrumented functions"), "{none}");
        assert!(none.contains("EPHYRA_COVERAGE_FILTER=<crate>"), "{none}");
        assert!(none.contains("`crate` or `crate::module`"), "{none}");
        assert!(!none.contains("defined in"), "{none}");
        let few = filter_warning("my_tests", 3, true).expect("a warning");
        assert!(few.contains("selects only 3 functions"), "{few}");
        assert!(few.contains("the crate the property is defined in"), "{few}");
        assert!(filter_warning("my_tests", 1, false).unwrap().contains("only 1 function;"));
        // Enough functions, or a deliberately narrow module or type.
        assert_eq!(filter_warning("my_lib", 40, true), None);
        assert_eq!(filter_warning("my_lib::parser", 2, false), None);
        assert_eq!(filter_warning("", 3, false), None);
        assert!(filter_warning("my_lib::parser", 0, false).is_some());
    }

    /// Under instrumentation the normalized spellings select this very
    /// module's functions, methods included.
    #[cfg(all(ephyra_instrumented, feature = "coverage"))]
    #[test]
    fn normalized_filters_select_instrumented_functions() {
        let model = crate::coverage::in_process::model().expect("the in-process model");
        let names = |filter: &str| -> Vec<String> {
            let tracker = Tracker::new(&model, filter, &[], &[]).expect("functions in this module");
            assert_eq!(tracker.matched(), tracker.selected().len() + tracker.absent().len());
            let all = model.functions();
            tracker.selected().iter().map(|&i| all[i].name.clone()).collect()
        };
        let plain = names("ephyra::coverage::tracker::Tracker");
        assert!(plain.iter().any(|n| n.contains("Tracker>::summary")), "{plain:?}");
        assert_eq!(names("<ephyra::coverage::tracker::Tracker>"), plain);
        assert_eq!(names("<ephyra::coverage::tracker::Tracker"), plain);
        assert_eq!(names(" ephyra::coverage::tracker::Tracker "), plain);
        let method = names("<ephyra::coverage::tracker::Tracker>::summary");
        assert!(!method.is_empty(), "{method:?}");
        assert!(method.iter().all(|n| n.contains("Tracker>::summary")), "{method:?}");
        assert!(
            Tracker::new(&model, "ephyra::coverage::tracker", &[], &[]).unwrap().matched()
                > plain.len()
        );
        assert!(Tracker::new(&model, "ephyra_no_such_crate", &[], &[]).is_none());
    }

    /// Nothing calls these, so no code is generated for them, except for
    /// `Meters::from(1u8)`.
    #[cfg(all(ephyra_instrumented, feature = "coverage"))]
    #[allow(dead_code)]
    mod uncalled {
        pub fn plain(x: u32) -> u32 {
            if x > 1 { x } else { 1 }
        }

        pub fn generic<T: Default>() -> Vec<T> {
            (0..3).map(|_| T::default()).collect()
        }

        pub trait Provides {
            fn provided(&self) -> u32 {
                7
            }
        }

        pub struct Meters(pub u64);

        macro_rules! from {
            ($($t:ty)*) => {$(
                impl From<$t> for Meters {
                    fn from(x: $t) -> Self {
                        Meters(x.into())
                    }
                }
            )*};
        }
        from!(u8 u16 u32);
    }

    #[cfg(all(ephyra_instrumented, feature = "coverage"))]
    #[test]
    fn functions_without_code_are_counted_as_unreached() {
        use crate::coverage::in_process;
        let model = in_process::model().expect("the in-process model");
        let path = "ephyra::coverage::tracker::tests::uncalled";
        let mut tracker = Tracker::new(&model, path, &[], &[]).expect("functions in the mapping");
        assert_eq!((tracker.selected().len(), tracker.matched()), (1, 7));
        let before = in_process::begin(tracker.window()).unwrap();
        std::hint::black_box(uncalled::Meters::from(1u8).0);
        assert_eq!(tracker.observe(in_process::end(before, tracker.window())).novelty, 1);
        let summary = tracker.summary(&model);
        assert_eq!((summary.functions_reached, summary.functions_total), (1, 7));
        assert_eq!((summary.counters_hit, summary.counters_total), (1, 1));
        let meters = |t: &str| format!("<{path}::Meters as core::convert::From<{t}>>::from");
        let names = ["generic::<_>", "generic::<_>::{closure#0}", "plain"];
        let mut unreached = vec![format!("<_ as {path}::Provides>::provided")];
        unreached.extend([meters("u16"), meters("u32")]);
        unreached.extend(names.map(|name| format!("{path}::{name}")));
        assert_eq!(summary.unreached, unreached);
        for name in &summary.unreached {
            let filtered = Tracker::new(&model, name, &[], &[]).expect(name);
            assert!(filtered.summary(&model).unreached.contains(name), "{name}");
        }
    }

    #[test]
    fn copies_share_slots() {
        let (x, y) = (Identity::Shared(1, 1), Identity::Shared(2, 1));
        let functions = [(x, 0..3), (y, 3..5), (x, 10..12), (x, 12..16), (Identity::Own(9), 5..7)];
        let canonical = canonical_slots(functions.into_iter(), 16);
        assert_eq!(canonical, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 1, 0, 1, 2, 15]);
        let hit: std::collections::BTreeSet<usize> =
            [1, 11, 4, 13].iter().map(|&s| canonical[s]).collect();
        assert_eq!(hit.len(), 2);
    }

    /// Copies of one function in a hand-built model count once.
    #[test]
    fn copies_count_once_in_the_summary() {
        let copy = |counters| Function { key: Some((7, 1)), ..Function::named("c::f", counters) };
        let model = Model::new(vec![copy(0..2), Function::named("c::g", 2..3), copy(3..5)], None);
        let mut tracker = Tracker::new(&model, "c", &[], &[]).expect("all three");
        let first = tracker.observe(Delta::from_sorted(vec![(0, 1)]));
        assert_eq!(first.novelty, 1);
        let other_copy = tracker.observe(Delta::from_sorted(vec![(3, 1), (4, 1)]));
        assert_eq!(other_copy.novelty, 1, "only the second counter is new");
        let summary = tracker.summary(&model);
        assert_eq!((summary.functions_reached, summary.functions_total), (1, 2));
        assert_eq!((summary.counters_hit, summary.counters_total), (2, 3));
        assert_eq!(summary.growth.points.last(), Some(&(2, 2)));
        assert_eq!(summary.unreached, ["c::g"]);
    }

    #[cfg(feature = "coverage")]
    #[test]
    fn tracker_matches_the_build() {
        use crate::coverage::in_process;
        let model = in_process::model().unwrap_or_default();
        match Tracker::new(&model, "", &[], &[]) {
            None => assert!(!in_process::available()),
            Some(mut tracker) => {
                let before = in_process::begin(tracker.window()).unwrap();
                // Instrumented code outside ephyra, so in the selection.
                let symbol = std::hint::black_box("_ZN3foo3barE");
                let _ = std::hint::black_box(rustc_demangle::try_demangle(symbol));
                let observation = tracker.observe(in_process::end(before, tracker.window()));
                assert_eq!(tracker.inputs, 1);
                let _ = observation;
                let summary = tracker.summary(&model);
                // The growth curve counts as the totals do.
                assert!(summary.counters_hit > 0, "{summary:?}");
                let last = summary.growth.points.last().map_or(0, |p| p.1);
                assert_eq!(last, summary.counters_hit as u64);
                // One per identity: copies in several codegen units count once.
                let all = model.functions();
                let identities: std::collections::BTreeSet<_> =
                    tracker.selected.iter().map(|&i| Identity::of(&all[i], i)).collect();
                assert_eq!(summary.functions_total, identities.len() + tracker.absent.len());
                assert!(summary.functions_total <= tracker.selected.len() + tracker.absent.len());
            },
        }
    }
}
