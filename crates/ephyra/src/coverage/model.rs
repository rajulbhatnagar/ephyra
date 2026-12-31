// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The coverage model: the instrumented functions, their counters and their
//! source regions, as data owned by whoever reads them.
//!
//! The tracker, the targets, fault localization and the grid read a
//! [`Model`] and the [`Delta`] of each input, and nothing else, so they
//! work the same whatever produced the model. The in-process reader under
//! the `coverage` feature builds one from the running binary's profile
//! data and coverage mapping; a [`LineTable`] builds one of source lines,
//! one counter per line, for a [`CoverageSource`](super::CoverageSource)
//! outside the process.

use std::{
    collections::{
        BTreeMap,
        HashMap,
    },
    ops::Range,
    sync::Arc,
};

/// Counters that increased between two snapshots, as `(index, increment)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delta {
    hits: Vec<(usize, u64)>,
}

impl Delta {
    /// A delta from `(index, increment)` pairs in any order: increments of
    /// the same index are added (saturating), and zero increments dropped.
    pub fn new(hits: impl IntoIterator<Item = (usize, u64)>) -> Delta {
        let mut hits: Vec<(usize, u64)> = hits.into_iter().filter(|&(_, n)| n > 0).collect();
        hits.sort_unstable_by_key(|&(i, _)| i);
        hits.dedup_by(|later, kept| {
            let same = later.0 == kept.0;
            if same {
                kept.1 = kept.1.saturating_add(later.1);
            }
            same
        });
        Delta { hits }
    }

    /// A delta from `(index, increment)` pairs sorted by index, each index
    /// once and each increment nonzero.
    #[cfg_attr(not(feature = "coverage"), allow(dead_code))]
    pub(crate) fn from_sorted(hits: Vec<(usize, u64)>) -> Delta {
        debug_assert!(hits.windows(2).all(|w| w[0].0 < w[1].0), "hits sorted by index");
        Delta { hits }
    }

    /// The counters hit, with how many times each was incremented.
    pub fn hits(&self) -> &[(usize, u64)] {
        &self.hits
    }

    /// Whether any counter was hit.
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    /// Whether the counter at `index` was hit.
    pub fn touches(&self, index: usize) -> bool {
        self.hits.binary_search_by_key(&index, |(i, _)| *i).is_ok()
    }

    /// Restrict to counters inside `range`.
    pub fn within(&self, range: &Range<usize>) -> Delta {
        Delta { hits: self.hits.iter().copied().filter(|(i, _)| range.contains(i)).collect() }
    }

    /// Set `values` to the increments of the counters in `range`, one slot
    /// per counter; `false`, leaving `values` alone, when none was hit.
    pub(crate) fn fill(&self, range: &Range<usize>, values: &mut Vec<u64>) -> bool {
        let first = self.hits.partition_point(|(i, _)| *i < range.start);
        if first >= self.hits.len() || self.hits[first].0 >= range.end {
            return false;
        }
        values.clear();
        values.resize(range.len(), 0);
        for &(i, count) in &self.hits[first..] {
            if i >= range.end {
                break;
            }
            values[i - range.start] = count;
        }
        true
    }
}

/// One instrumented function: its demangled name and the counters that
/// belong to it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Function {
    /// Demangled name, e.g. `my_crate::module::function`, or for C++
    /// `ns::Type::method(int) const`, after a `<file>: ` prefix for a
    /// function with internal linkage. A C++ function's name is its own:
    /// where two would read the same, a constructor or destructor gets its
    /// variant (`… [C1]`, `… [D0]`) and any other a number (`…#2`). Rust
    /// names read as `rustc_demangle` prints them, so copies of one Rust
    /// function can share a name. C and other unmangled names are as the
    /// profile records them.
    pub name: String,
    /// The profile name `name` was read from, as the binary records it:
    /// the symbol (mangled for Rust and C++), after a `<file>:` prefix for
    /// a function with internal linkage; `<unknown 0x…>` when the binary
    /// has no name for it. Itanium spells namespace `ns` as `_ZN2ns`
    /// (`_ZNK2ns` for const members), so matching that prefix here selects
    /// by what the mangling says rather than by how `name` reads.
    pub symbol: String,
    /// `name` without the suffix that tells it apart.
    pub(crate) base: String,
    /// The qualified name filters match: no file prefix, parameters or
    /// suffix (`ns::Type::method`).
    pub(crate) path: String,
    /// The identity that copies of one function share (for the in-process
    /// reader, its profile name hash and structural hash: one copy per
    /// codegen unit); `None` for a function that is its own.
    pub(crate) key: Option<(u64, u64)>,
    /// Indices of this function's counters in the model's counter space
    /// (for the in-process reader, into a `Snapshot`).
    pub counters: Range<usize>,
}

impl Function {
    /// A function named `name`, read as is (the name is its symbol and its
    /// path), with no copies.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn named(name: &str, counters: Range<usize>) -> Function {
        Function {
            name: name.into(),
            symbol: name.into(),
            base: name.into(),
            path: name.into(),
            key: None,
            counters,
        }
    }
}

/// A counter reference as stored in a region or an expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "coverage"), allow(dead_code))]
pub(crate) enum Counter {
    /// Always zero.
    Zero,
    /// The function's counter with this index.
    Ref(u32),
    /// The sum of the expression with this index.
    Add(u32),
    /// The difference of the expression with this index.
    Sub(u32),
}

/// What a region stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "coverage"), allow(dead_code))]
pub(crate) enum Kind {
    /// Code with a count.
    Code,
    /// A branch with a true count and a false count (nightly
    /// `-Z coverage-options=branch`).
    Branch,
    /// A gap between statements; carries a count but is not code.
    Gap,
    /// Code the compiler skipped.
    Skipped,
    /// A macro expansion into another file.
    Expansion,
    /// An MC/DC decision.
    Decision,
}

/// One source region of a function.
#[derive(Clone, Debug)]
pub(crate) struct Region {
    pub kind: Kind,
    /// Index into [`SourceMap::files`].
    pub file: usize,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    /// The region's count (the true count of a branch).
    pub counter: Counter,
    /// The false count of a branch, else `Zero`.
    pub false_counter: Counter,
}

/// A function's source regions and the counter expressions they refer to.
#[derive(Clone, Debug)]
pub(crate) struct MappedFunction {
    /// Expression operands; whether an expression adds or subtracts is
    /// carried by the [`Counter`] that refers to it.
    pub expressions: Vec<(Counter, Counter)>,
    pub regions: Vec<Region>,
}

impl MappedFunction {
    /// Evaluate a counter over the function's counter values.
    #[cfg(test)]
    pub fn eval(&self, counter: Counter, values: &[u64]) -> u64 {
        self.evaluator(values).eval(counter)
    }

    /// An evaluator of counters over `values` that evaluates each expression
    /// once, for evaluating many counters over the same values.
    pub fn evaluator<'a>(&'a self, values: &'a [u64]) -> Evaluator<'a> {
        Evaluator { function: self, values, memo: vec![Slot::Unknown; 2 * self.expressions.len()] }
    }

    /// The count of every line the function's code covers, as
    /// `(file, line) -> count`, following llvm-cov: a line takes the count
    /// of the innermost region containing it, so a line inside an untaken
    /// branch reads 0 even though the enclosing function ran. Branch
    /// regions contribute both arms.
    pub fn line_counts(&self, values: &[u64]) -> BTreeMap<(usize, u32), u64> {
        // (count, region span in lines, region span in columns) per line;
        // a smaller span wins.
        let mut lines: BTreeMap<(usize, u32), (u64, u32, u32)> = BTreeMap::new();
        let mut eval = self.evaluator(values);
        for region in &self.regions {
            let count = match region.kind {
                Kind::Code => eval.eval(region.counter),
                Kind::Branch => {
                    eval.eval(region.counter).saturating_add(eval.eval(region.false_counter))
                },
                _ => continue,
            };
            let span_lines = region.end_line.saturating_sub(region.start_line);
            let span_cols = if span_lines == 0 {
                region.end_col.saturating_sub(region.start_col)
            } else {
                u32::MAX
            };
            for line in region.start_line..=region.end_line {
                let entry = lines.entry((region.file, line)).or_insert((count, u32::MAX, u32::MAX));
                if (span_lines, span_cols) <= (entry.1, entry.2) {
                    *entry = (count, span_lines, span_cols);
                }
            }
        }
        lines.into_iter().map(|(key, (count, _, _))| (key, count)).collect()
    }
}

/// What [`Evaluator`] knows of one expression's value.
#[derive(Clone, Copy, Debug)]
enum Slot {
    Unknown,
    /// Being evaluated: an expression that reaches it again is cyclic.
    Visiting,
    Done(u64),
}

/// Evaluates a function's counters over one set of counter values; see
/// [`MappedFunction::evaluator`]. Each expression is evaluated once, without
/// recursion, so an expression DAG that doubles at every level costs its
/// size; an operand that makes an expression cyclic (a corrupt mapping)
/// counts 0, and so does an expression or a counter that does not exist.
pub(crate) struct Evaluator<'a> {
    function: &'a MappedFunction,
    values: &'a [u64],
    /// By expression `i`: `2 i` subtracts, `2 i + 1` adds.
    memo: Vec<Slot>,
}

impl Evaluator<'_> {
    /// `counter`'s value.
    pub fn eval(&mut self, counter: Counter) -> u64 {
        match self.slot(counter) {
            Some(slot) => {
                self.evaluate(slot);
                self.operand(counter)
            },
            None => self.operand(counter),
        }
    }

    /// The memo slot of an expression counter, when the expression exists.
    fn slot(&self, counter: Counter) -> Option<usize> {
        let (i, add) = match counter {
            Counter::Sub(i) => (i as usize, 0),
            Counter::Add(i) => (i as usize, 1),
            _ => return None,
        };
        (i < self.function.expressions.len()).then_some(2 * i + add)
    }

    /// `counter`'s value as known now: an expression not done yet counts 0.
    fn operand(&self, counter: Counter) -> u64 {
        match counter {
            Counter::Zero => 0,
            Counter::Ref(i) => self.values.get(i as usize).copied().unwrap_or(0),
            _ => {
                match self.slot(counter).map(|s| self.memo[s]) {
                    Some(Slot::Done(v)) => v,
                    _ => 0,
                }
            },
        }
    }

    /// Evaluate the expression in `root` and every one it depends on, depth
    /// first with a stack of its own.
    fn evaluate(&mut self, root: usize) {
        let mut stack = vec![(root, false)];
        while let Some((slot, expanded)) = stack.pop() {
            let (l, r) = self.function.expressions[slot / 2];
            match (self.memo[slot], expanded) {
                (Slot::Done(_), _) => {},
                // Reached again from below itself: a cycle, broken here.
                (Slot::Visiting, false) => {},
                (Slot::Unknown, _) => {
                    self.memo[slot] = Slot::Visiting;
                    stack.push((slot, true));
                    for operand in [l, r] {
                        if let Some(s) = self.slot(operand)
                            && !matches!(self.memo[s], Slot::Done(_))
                        {
                            stack.push((s, false));
                        }
                    }
                },
                (Slot::Visiting, true) => {
                    let (l, r) = (self.operand(l), self.operand(r));
                    let v = if slot % 2 == 1 { l.saturating_add(r) } else { l.saturating_sub(r) };
                    self.memo[slot] = Slot::Done(v);
                },
            }
        }
    }
}

/// Which source regions the model's functions stand for: the file names
/// and, per function, its regions when they are known.
#[derive(Clone, Debug, Default)]
pub(crate) struct SourceMap {
    /// Every file name a region refers to.
    files: Vec<String>,
    /// The parsed region sets; several functions may share one, and some
    /// may belong to none.
    bodies: Vec<MappedFunction>,
    /// Per function of the model, in order, its entry in `bodies`.
    of: Vec<Option<usize>>,
}

impl SourceMap {
    /// A map over `files` whose function `i` has the regions `bodies[of[i]]`.
    #[cfg_attr(not(feature = "coverage"), allow(dead_code))]
    pub(crate) fn new(
        files: Vec<String>,
        bodies: Vec<MappedFunction>,
        of: Vec<Option<usize>>,
    ) -> SourceMap {
        SourceMap { files, bodies, of }
    }

    /// Every file name a region refers to.
    pub(crate) fn files(&self) -> &[String] {
        &self.files
    }
}

/// The coverage model: every instrumented function with its counters and,
/// when the source mapping is known, its regions. What a run's tracker,
/// targets, fault localization and grid read; opaque, built by the
/// in-process reader or by a [`LineTable`].
#[derive(Clone, Debug, Default)]
pub struct Model {
    functions: Vec<Function>,
    /// The functions the source map lists that have no counters, because
    /// nothing calls them, each with the crate of its definition. Function
    /// `functions.len() + i` of the model is `absent[i]`.
    absent: Vec<(Function, String)>,
    map: Option<SourceMap>,
}

impl Model {
    /// A model over `functions`; `map` (with one entry per function) is
    /// `None` when the source regions are unknown, which leaves the
    /// targets, fault localization, the grid and per-input lines
    /// unavailable while the tracker still works.
    #[cfg_attr(not(feature = "coverage"), allow(dead_code))]
    pub(crate) fn new(functions: Vec<Function>, map: Option<SourceMap>) -> Model {
        Model::with_absent(functions, Vec::new(), map)
    }

    /// A model over `functions` and the functions without counters in
    /// `absent`, each with the crate of its definition; `map` has one entry
    /// per function of both, in that order. Functions without counters are
    /// known only from a source map, so without one `absent` is ignored.
    #[cfg_attr(not(feature = "coverage"), allow(dead_code))]
    pub(crate) fn with_absent(
        functions: Vec<Function>,
        absent: Vec<(Function, String)>,
        map: Option<SourceMap>,
    ) -> Model {
        let absent = if map.is_some() { absent } else { Vec::new() };
        assert!(
            map.as_ref().is_none_or(|m| {
                m.of.len() == functions.len() + absent.len()
                    && m.of.iter().flatten().all(|&b| b < m.bodies.len())
            }),
            "a source map has one entry per function, each naming one of its region sets"
        );
        assert!(
            absent.iter().all(|(f, _)| f.counters.is_empty()),
            "a function without code has no counters"
        );
        Model { functions, absent, map }
    }

    /// The instrumented functions, in counter order.
    pub fn functions(&self) -> &[Function] {
        &self.functions
    }

    /// The source map, or `None` when the regions are unknown.
    pub(crate) fn map(&self) -> Option<&SourceMap> {
        self.map.as_ref()
    }

    /// Function `index` of the model: one of [`functions`](Model::functions)
    /// when `index` is below their number, else one without counters (see
    /// [`absent_in`](Model::absent_in)).
    pub(crate) fn function(&self, index: usize) -> &Function {
        match index.checked_sub(self.functions.len()) {
            None => &self.functions[index],
            Some(i) => &self.absent[i].0,
        }
    }

    /// The model indices (see [`function`](Model::function)) of the
    /// functions without counters defined in the crate of the normalized
    /// `filter`, or in any crate when it is empty: nothing calls them, but
    /// the source map lists them. Empty without a source map.
    pub(crate) fn absent_in(&self, filter: &str) -> Vec<usize> {
        let krate = filter.split("::").next().unwrap_or_default();
        let start = self.functions.len();
        self.absent
            .iter()
            .enumerate()
            .filter(|(_, (_, of))| krate.is_empty() || of == krate)
            .map(|(i, _)| start + i)
            .collect()
    }

    /// The regions of function `index` of the model (see
    /// [`function`](Model::function)), or `None` when the model has no
    /// source map or that function has no regions in it.
    pub(crate) fn mapped(&self, index: usize) -> Option<&MappedFunction> {
        let map = self.map.as_ref()?;
        map.of.get(index).copied().flatten().map(|b| &map.bodies[b])
    }
}

/// A model of source lines that grows: each function added gets one
/// counter per line, after every counter added before, so a model taken
/// earlier is a prefix of a later one. What a coverage source outside the
/// process (a worker that reports the lines it ran) builds its model with.
///
/// ```
/// use ephyra::coverage::LineTable;
///
/// let mut table = LineTable::new();
/// let parse = table.add("/src/parse.py", "parse::parse", &[3, 4, 7]);
/// assert_eq!(parse, 0..3);
/// let model = table.model();
/// assert_eq!(model.functions()[0].name, "parse::parse");
/// assert_eq!(table.add("/src/parse.py", "parse::helper", &[10]), 3..4);
/// // The model taken before is unchanged; a new one has both functions.
/// assert_eq!((model.functions().len(), table.model().functions().len()), (1, 2));
/// ```
#[derive(Clone, Debug)]
pub struct LineTable {
    model: Arc<Model>,
    counters: usize,
    file_ids: HashMap<String, usize>,
}

impl Default for LineTable {
    fn default() -> Self {
        LineTable::new()
    }
}

impl LineTable {
    /// An empty table, with a source map (so lines, targets and the grid
    /// work as functions are added).
    pub fn new() -> Self {
        let model =
            Model { functions: Vec::new(), absent: Vec::new(), map: Some(SourceMap::default()) };
        LineTable { model: Arc::new(model), counters: 0, file_ids: HashMap::new() }
    }

    /// Add the function `name` of `file` with `lines`, one counter each, in
    /// the order given; returns its counters.
    pub fn add(&mut self, file: &str, name: &str, lines: &[u32]) -> Range<usize> {
        let next_file = self.file_ids.len();
        let file_id = *self.file_ids.entry(file.to_string()).or_insert(next_file);
        let counters = self.counters..self.counters + lines.len();
        self.counters = counters.end;
        let model = Arc::make_mut(&mut self.model);
        let map = model.map.get_or_insert_with(SourceMap::default);
        if file_id == map.files.len() {
            map.files.push(file.to_string());
        }
        let regions = lines
            .iter()
            .enumerate()
            .map(|(i, &line)| {
                Region {
                    kind: Kind::Code,
                    file: file_id,
                    start_line: line,
                    start_col: 1,
                    end_line: line,
                    end_col: u32::MAX,
                    counter: Counter::Ref(i as u32),
                    false_counter: Counter::Zero,
                }
            })
            .collect();
        map.of.push(Some(map.bodies.len()));
        map.bodies.push(MappedFunction { expressions: Vec::new(), regions });
        model.functions.push(Function::named(name, counters.clone()));
        counters
    }

    /// Counters (lines) in the table.
    pub fn counters(&self) -> usize {
        self.counters
    }

    /// Distinct files in the table.
    pub fn files(&self) -> usize {
        self.file_ids.len()
    }

    /// Functions in the table.
    pub fn functions(&self) -> usize {
        self.model.functions.len()
    }

    /// The model of everything added so far. Taking it is cheap; the next
    /// [`add`](Self::add) after it copies the table once.
    pub fn model(&self) -> Arc<Model> {
        Arc::clone(&self.model)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::CoverageTarget,
            coverage::{
                lines_hit,
                locate::Spectrum,
                targets::Targets,
                tracker::Tracker,
            },
        },
    };

    /// `my_crate::parse` (counters 0..2) runs lines 10 to 12 of
    /// `/work/src/lib.rs`, line 11 under its second counter;
    /// `my_crate::helper` (counter 2) has no regions.
    fn model(mapped: bool) -> Model {
        let code = |start_line, end_line, counter| {
            Region {
                kind: Kind::Code,
                file: 0,
                start_line,
                start_col: 1,
                end_line,
                end_col: u32::MAX,
                counter,
                false_counter: Counter::Zero,
            }
        };
        let parse = MappedFunction {
            expressions: Vec::new(),
            regions: vec![code(10, 12, Counter::Ref(0)), code(11, 11, Counter::Ref(1))],
        };
        let functions = vec![
            Function::named("my_crate::parse", 0..2),
            Function::named("my_crate::helper", 2..3),
        ];
        let map = mapped.then(|| {
            SourceMap::new(vec!["/work/src/lib.rs".into()], vec![parse], vec![Some(0), None])
        });
        Model::new(functions, map)
    }

    /// The consumers read nothing but the model and the deltas they are
    /// given, so a model built by hand drives them without the in-process
    /// reader.
    /// An expression that refers to itself (a corrupt mapping) reads its cyclic
    /// operand as 0; one that does not exist reads 0.
    #[test]
    fn cyclic_and_missing_expressions_count_zero() {
        let f = MappedFunction {
            expressions: vec![
                (Counter::Add(0), Counter::Ref(0)),
                (Counter::Sub(1), Counter::Ref(1)),
            ],
            regions: Vec::new(),
        };
        assert_eq!(f.eval(Counter::Add(0), &[3, 4]), 3);
        assert_eq!(f.eval(Counter::Sub(1), &[3, 4]), 0);
        assert_eq!(f.eval(Counter::Add(7), &[3, 4]), 0);
        let mut eval = f.evaluator(&[3, 4]);
        assert_eq!((eval.eval(Counter::Add(0)), eval.eval(Counter::Ref(1))), (3, 4));
    }

    #[test]
    fn the_consumers_read_only_the_model() {
        let model = model(true);
        assert!(model.mapped(0).is_some() && model.mapped(1).is_none());
        let mut tracker = Tracker::new(&model, "my_crate", &[], &[]).expect("both functions");
        assert_eq!(tracker.selected(), [0, 1]);
        assert_eq!(tracker.window(), &(0..3));
        let outer = Delta::from_sorted(vec![(0, 1)]);
        let both = Delta::from_sorted(vec![(0, 2), (1, 1)]);
        assert_eq!(tracker.observe(outer.clone()).novelty, 1);
        assert_eq!(tracker.observe(both.clone()).novelty, 2, "a new class and a new counter");
        let summary = tracker.summary(&model);
        assert_eq!((summary.functions_reached, summary.functions_total), (1, 2));
        assert_eq!((summary.counters_hit, summary.counters_total), (2, 3));
        assert_eq!(summary.unreached, ["my_crate::helper"]);

        let lines = lines_hit(&model, &outer, tracker.selected()).expect("a source map");
        assert_eq!(lines["/work/src/lib.rs"], [10, 12], "line 11 is its own region");
        let lines = lines_hit(&model, &both, tracker.selected()).unwrap();
        assert_eq!(lines["/work/src/lib.rs"], [10, 11, 12]);

        let target = CoverageTarget::new("src/lib.rs", 11..=11);
        let mut targets = Targets::resolve(&model, vec![target], "my_crate").expect("a source map");
        assert_eq!(targets.functions(), [0]);
        assert!(!targets.observe(&model, &outer, 0));
        assert!(targets.observe(&model, &both, 1));
        let outcome = &targets.outcomes()[0];
        assert_eq!((outcome.hits, outcome.first_hit_at, outcome.function_inputs), (1, Some(1), 2));

        let mut spectrum = Spectrum::new(&model, tracker.selected()).expect("a source map");
        spectrum.observe(&model, &outer, false);
        spectrum.observe(&model, &both, true);
        let ranked = spectrum.rank(&model, None, 10);
        assert_eq!((ranked.passing, ranked.failing, ranked.regions), (1, 1, 2));
        let top = &ranked.suspects[0];
        assert_eq!(
            (top.function.as_str(), top.start_line, top.end_line),
            ("my_crate::parse", 10, 12)
        );
        assert_eq!(top.scores.ochiai, 1.0, "the inner region runs in the failing input only");
    }

    /// Without a source map the tracker still works, and everything that
    /// needs regions is unavailable.
    #[test]
    fn a_model_without_a_source_map_tracks_counters_only() {
        let model = model(false);
        let mut tracker = Tracker::new(&model, "", &[], &[]).expect("every function");
        assert_eq!(tracker.observe(Delta::from_sorted(vec![(2, 1)])).novelty, 1);
        assert!(model.mapped(0).is_none());
        assert!(lines_hit(&model, &Delta::default(), tracker.selected()).is_none());
        assert!(Spectrum::new(&model, tracker.selected()).is_none());
        assert!(
            Targets::resolve(&model, vec![CoverageTarget::new("src/lib.rs", 1..=2)], "").is_none()
        );
        assert!(crate::coverage::grid::Grid::new(&model, &[]).is_none());
        assert!(Tracker::new(&Model::default(), "", &[], &[]).is_none());
        let absent = vec![(Function::named("my_crate::unused", 0..0), "my_crate".into())];
        let model = Model::with_absent(model.functions().to_vec(), absent, None);
        assert!(model.absent_in("").is_empty(), "known only from a source map");
    }

    /// A function the source map lists without counters, because nothing
    /// calls it, is of the model too: the tracker counts it as never reached
    /// when its crate is filtered, a target on its lines names it, and the
    /// grid shows its lines.
    #[test]
    fn functions_without_counters_are_never_reached() {
        let model = model(true);
        let unused = |line| {
            MappedFunction {
                expressions: Vec::new(),
                regions: vec![Region {
                    kind: Kind::Code,
                    file: 0,
                    start_line: line,
                    start_col: 1,
                    end_line: line + 2,
                    end_col: u32::MAX,
                    counter: Counter::Zero,
                    false_counter: Counter::Zero,
                }],
            }
        };
        let parse = model.mapped(0).unwrap().clone();
        let map = SourceMap::new(
            vec!["/work/src/lib.rs".into()],
            vec![parse, unused(20), unused(30)],
            vec![Some(0), None, Some(1), Some(2)],
        );
        let absent = vec![
            (Function::named("my_crate::unused", 0..0), "my_crate".into()),
            (Function::named("<other::T as my_crate::Tr>::f", 0..0), "other".into()),
        ];
        let model = Model::with_absent(model.functions().to_vec(), absent, Some(map));
        assert_eq!(model.absent_in("my_crate::parse"), [2]);
        assert_eq!(model.absent_in("other"), [3]);
        assert_eq!(model.absent_in(""), [2, 3]);
        assert_eq!(model.function(3).name, "<other::T as my_crate::Tr>::f");

        let mut tracker = Tracker::new(&model, "my_crate", &[], &[]).expect("functions");
        assert_eq!(
            (tracker.selected(), tracker.absent(), tracker.matched()),
            (&[0, 1][..], &[2][..], 3)
        );
        tracker.observe(Delta::from_sorted(vec![(0, 1)]));
        let summary = tracker.summary(&model);
        assert_eq!((summary.functions_reached, summary.functions_total), (1, 3));
        assert_eq!((summary.counters_hit, summary.counters_total), (1, 3));
        assert_eq!(summary.unreached, ["my_crate::helper", "my_crate::unused"]);
        let only = Tracker::new(&model, "my_crate::unused", &[], &[]).expect("a function");
        assert_eq!((only.selected(), only.absent(), only.window()), (&[][..], &[2][..], &(0..0)));

        // A target selects a function without counters only of the filter's crate.
        let target = |line| CoverageTarget::new("src/lib.rs", line..=line);
        let targets = Targets::resolve(&model, vec![target(21), target(31)], "my_crate").unwrap();
        assert_eq!((targets.functions(), targets.absent()), (vec![], &[2][..]));
        assert_eq!(targets.unresolved().count(), 1, "the other crate's function is not a target");
        assert_eq!(targets.outcomes()[0].functions, ["my_crate::unused"]);
        let targets = Targets::resolve(&model, vec![target(31)], "other").unwrap();
        assert_eq!(targets.absent(), [3]);
        let tracker = Tracker::new(&model, "my_crate::parse", &[], targets.absent()).unwrap();
        assert_eq!(tracker.absent(), [3], "the target's, outside the filter");

        // A source's model gains them when it is first built (an LLVM child's):
        // the tracker and the targets select them as the empty model grows.
        let empty =
            Model::new(Vec::new(), Some(SourceMap::new(Vec::new(), Vec::new(), Vec::new())));
        let mut targets = Targets::resolve(&empty, vec![target(21)], "my_crate").unwrap();
        let mut tracker = Tracker::growing(&empty, "my_crate", &[], targets.absent());
        assert!(tracker.absent().is_empty() && targets.absent().is_empty());
        let owners = targets.grow(&model, 0);
        let owners_without_code = targets.gain_absent(&model);
        tracker.grow(&model, &owners);
        tracker.select_absent(&model, &owners_without_code);
        assert_eq!((tracker.selected(), tracker.absent()), (&[0, 1][..], &[2][..]));
        assert_eq!((owners_without_code, tracker.matched()), (vec![2], 3));
        assert_eq!(targets.outcomes()[0].functions, ["my_crate::unused"]);

        let grid = crate::coverage::grid::Grid::new(&model, &[]).expect("a source map");
        let facts = crate::coverage::grid::Facts {
            property: "p",
            seed: 1,
            tests: 1,
            filter: "my_crate",
            inputs: 1,
            source: "in-process",
            has_counts: true,
            novelty_only: false,
        };
        let html = grid.render(&model, (&[0], &[2]), &facts, &[], &[], &|_| None);
        assert!(html.contains("my_crate::unused") && html.contains("my_crate::parse"));
        assert!(!html.contains("other::T"));
    }
}
