// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The coverage grid: a self-contained HTML page with every tracked
//! function's lines, how many inputs executed each, the targets and the
//! sampled inputs, from which a line range can be turned into a new target
//! and a brief for the agent that will rewrite the generator.

use std::collections::{
    BTreeMap,
    BTreeSet,
};

use super::{
    model::{
        Delta,
        Model,
    },
    targets::TargetOutcome,
};

/// What the page says about the run it shows.
pub(crate) struct Facts<'a> {
    pub property: &'a str,
    pub seed: u64,
    pub tests: u64,
    pub filter: &'a str,
    /// Inputs observed.
    pub inputs: u64,
    /// The coverage source's name (`in-process`).
    pub source: &'a str,
    /// Whether execution counts mean anything.
    pub has_counts: bool,
    /// Whether the source reports a line only once per run, so the per-input
    /// counts are not counts of inputs.
    pub novelty_only: bool,
}

/// Per-line accumulation over a run for the tracked functions, which
/// [`observe`](Grid::observe) and [`render`](Grid::render) take as indices
/// into [`Model::functions`], with the model the grid was made for.
pub(crate) struct Grid {
    /// The property's own functions, for the page to point at one.
    property_fns: Vec<usize>,
    /// Inputs that entered each selected function.
    entered: BTreeMap<usize, u64>,
    /// (function, file, line) -> (inputs that executed it, executions).
    lines: BTreeMap<(usize, usize, u32), (u64, u64)>,
    /// (function, file, line) executed by a call outside the inputs.
    outside: BTreeSet<(usize, usize, u32)>,
}

impl Grid {
    /// Start accumulating; `None` when `model` has no source map.
    pub fn new(model: &Model, property_fns: &[usize]) -> Option<Grid> {
        model.map()?;
        Some(Grid {
            property_fns: property_fns.to_vec(),
            entered: BTreeMap::new(),
            lines: BTreeMap::new(),
            outside: BTreeSet::new(),
        })
    }

    /// Fold one input's counter delta in.
    pub fn observe(&mut self, model: &Model, delta: &Delta, selected: &[usize]) {
        let all = model.functions();
        let mut values = Vec::new();
        for &fi in selected {
            if !delta.fill(&all[fi].counters, &mut values) {
                continue;
            }
            let Some(mapped) = model.mapped(fi) else {
                continue;
            };
            *self.entered.entry(fi).or_default() += 1;
            for ((file, line), count) in mapped.line_counts(&values) {
                if count > 0 {
                    let entry = self.lines.entry((fi, file, line)).or_default();
                    entry.0 += 1;
                    entry.1 = entry.1.saturating_add(count);
                }
            }
        }
    }

    /// Fold in the delta of a call outside the inputs: its lines count as
    /// executed, by no input.
    pub fn credit_run(&mut self, model: &Model, delta: &Delta, selected: &[usize]) {
        let all = model.functions();
        let mut values = Vec::new();
        for &fi in selected {
            if !delta.fill(&all[fi].counters, &mut values) {
                continue;
            }
            let Some(mapped) = model.mapped(fi) else {
                continue;
            };
            for ((file, line), count) in mapped.line_counts(&values) {
                if count > 0 {
                    self.outside.insert((fi, file, line));
                }
            }
        }
    }

    /// Render the page. `tracked` is `(selected, absent)`: the tracked
    /// functions with counters, then those without code in the binary, as
    /// indices of `model` (see [`Model::function`]); `samples` are
    /// `(debug, origin, size)`; `text` reads a file the model names, for its
    /// source lines.
    pub fn render(
        &self,
        model: &Model,
        (selected, absent): (&[usize], &[usize]),
        facts: &Facts<'_>,
        targets: &[TargetOutcome],
        samples: &[(String, String, usize)],
        text: &dyn Fn(&str) -> Option<String>,
    ) -> String {
        use serde_json::json;
        let all = model.functions();
        let map_files = model.map().map_or(&[][..], |m| m.files());
        let property_fn = self
            .property_fns
            .iter()
            .max_by_key(|&&fi| {
                (
                    all[fi].path.ends_with("::__ephyra_property"),
                    self.entered.get(&fi).copied().unwrap_or(0),
                )
            })
            .map(|&fi| all[fi].name.clone());
        let mut files: BTreeMap<usize, Vec<serde_json::Value>> = BTreeMap::new();
        let mut reached = 0usize;
        // Indices past the end of `all` stand for functions that no input
        // entered, without code in the binary.
        let tracked = selected.iter().chain(absent).map(|&fi| (fi, model.function(fi)));
        for (fi, function) in tracked {
            let Some(mapped) = model.mapped(fi) else {
                continue;
            };
            // The lines the function owns, grouped by file (macro
            // expansions can put a few elsewhere).
            let mut per_file: BTreeMap<usize, Vec<serde_json::Value>> = BTreeMap::new();
            let mut outside = false;
            for ((file, line), _) in mapped.line_counts(&[]) {
                let (inputs, count) = self.lines.get(&(fi, file, line)).copied().unwrap_or((0, 0));
                // A fourth element: executed, but only outside the inputs.
                let row = if inputs == 0 && self.outside.contains(&(fi, file, line)) {
                    outside = true;
                    json!([line, inputs, count, 1])
                } else {
                    json!([line, inputs, count])
                };
                per_file.entry(file).or_default().push(row);
            }
            let entered = self.entered.get(&fi).copied().unwrap_or(0);
            if entered > 0 || outside {
                reached += 1;
            }
            for (file, lines) in per_file {
                let start = lines.first().and_then(|l| l[0].as_u64()).unwrap_or(0);
                let end = lines.last().and_then(|l| l[0].as_u64()).unwrap_or(0);
                files.entry(file).or_default().push(json!({
                    "name": function.name,
                    "path": function.path,
                    "module": module_of(&function.path),
                    "start": start,
                    "end": end,
                    "inputs": entered,
                    "lines": lines,
                }));
            }
        }
        let files_json: Vec<serde_json::Value> = files
            .iter()
            .map(|(&file, functions)| {
                let path = map_files[file].as_str();
                json!({
                    "path": path,
                    "display": super::display_path(path),
                    "source": text(path).map(|t| lines_of(&t)),
                    "functions": functions,
                })
            })
            .collect();
        let targets_json: Vec<serde_json::Value> = targets
            .iter()
            .map(|t| {
                // Several crates can have a `src/lib.rs`. Link to a rendered
                // file that contains at least one of the target's lines.
                let range = u64::from(t.target.begin_line)..=u64::from(t.target.end_line);
                let file_idx = files.iter().position(|(&file, functions)| {
                    super::locate::same_file(&map_files[file], &t.target.file)
                        && functions
                            .iter()
                            .flat_map(|f| f["lines"].as_array().expect("rendered lines"))
                            .any(|line| line[0].as_u64().is_some_and(|n| range.contains(&n)))
                });
                json!({
                    "file": t.target.file,
                    "begin_line": t.target.begin_line,
                    "end_line": t.target.end_line,
                    "file_index": file_idx,
                    "functions": t.functions,
                    "hits": t.hits,
                    "first_hit_at": t.first_hit_at,
                    "function_inputs": t.function_inputs,
                })
            })
            .collect();
        let data = json!({
            "property": facts.property,
            "seed": facts.seed,
            "tests": facts.tests,
            "inputs": facts.inputs,
            "filter": facts.filter,
            "source": facts.source,
            "has_counts": facts.has_counts,
            "novelty_only": facts.novelty_only,
            "functions_reached": reached,
            "property_fn": property_fn,
            "generated": timestamp(),
            "files": files_json,
            "targets": targets_json,
            "samples": samples.iter().map(|(debug, origin, size)| json!({"debug": debug, "origin": origin, "size": size})).collect::<Vec<_>>(),
        });
        // `<` occurs only inside JSON strings, where `\u003c` means the same: no
        // name or file text can end the script element or open a comment in it.
        let payload = data.to_string().replace('<', "\\u003c");
        include_str!("grid.html").replacen("__EPHYRA_DATA__", &payload, 1).replacen(
            "<title>ephyra coverage</title>",
            &format!("<title>ephyra coverage: {}</title>", escape(facts.property)),
            1,
        )
    }
}

/// The path of a function name: everything before its last `::`.
fn module_of(name: &str) -> String {
    match name.rfind("::") {
        Some(i) => name[..i].to_string(),
        None => name.to_string(),
    }
}

/// The text of a file the compiler recorded, when it can be read and is not
/// huge: the in-process reader of source for the page.
pub(crate) fn compiled_source(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.len() > 2_000_000 {
        return None;
    }
    Some(text)
}

fn lines_of(text: &str) -> Vec<String> {
    text.lines().map(|l| l.to_string()).collect()
}

/// The current time as `YYYY-MM-DD HH:MM UTC`.
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let rem = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, (rem % 3600) / 60)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_and_stems() {
        assert_eq!(module_of("bst::main::{closure#1}"), "bst::main");
        assert_eq!(module_of("<bst::Tree>::insert"), "<bst::Tree>");
        assert_eq!(module_of("main"), "main");
        assert_eq!(crate::file_stem("runner::tests::x"), "runner_tests_x");
        assert_eq!(crate::file_stem("  "), "unnamed");
    }

    #[test]
    fn timestamps_are_civil_dates() {
        let stamp = timestamp();
        assert_eq!(stamp.len(), "2026-09-06 21:18 UTC".len(), "{stamp}");
        assert!(stamp.starts_with("20"), "{stamp}");
    }
}
