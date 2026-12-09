// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! V8 block coverage to source lines: what a Node worker's coverage source reads
//! `Profiler.takePreciseCoverage` with.
//!
//! V8 reports, per function of a script, ranges of UTF-16 offsets into the script's
//! source with how many times each ran; the first range is the function's own. Ranges
//! nest, and V8 leaves out a range whose count equals its parent's. A line's count
//! is the count of the **innermost range around its first character**: the shortest
//! range containing that offset (of equal ones, the last reported), as llvm-cov reads
//! regions. A range never marks every line it spans: a block that starts in the
//! middle of a line (`if (x) { return 1; }`) says nothing of the line's start.
//!
//! Lines are split at `\n` only, as the grid shows them. A line's first character is
//! its first that is neither blank nor a closing `}`, `)`, `]` or a `;` or `,` after
//! one, so `} else if (y) {` reads at its `else`, which V8 counts with the branch that
//! reaches it; but when that character is a `{` after such closers (`) {`, ending a
//! header over several lines), the line reads at the last closer, outside the block
//! V8 starts at the `{`. A line holds code when it has a first character and that does not
//! start a `//` or `/*` comment or a `*` comment continuation (`*` then a blank, `/`,
//! `*` or nothing: a line continuing `a\n  * b` reads as a comment). Lines inside a
//! block comment or a template literal read as code of what is around them.
//!
//! A line belongs to the outermost function around its first character other than
//! the script's top level (its module body) and V8's synthetic functions (named
//! `<...>`: `<instance_members_initializer>`, whose range is a whole class body), so
//! a class's field initializers, like its header, belong to no function. (A method
//! with a computed name starting `<`, `['<x>']() {}`, is taken for one too.)

use std::cmp::Reverse;

use serde::Deserialize;

/// One range of V8 block coverage: `[start, end)` in UTF-16 code units, and its count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Block {
    #[serde(rename = "startOffset")]
    pub(crate) start: u64,
    #[serde(rename = "endOffset")]
    pub(crate) end: u64,
    pub(crate) count: u64,
}

impl Block {
    fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// One function of V8 precise coverage: its name and its ranges, its own first.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Function {
    #[serde(rename = "functionName")]
    pub(crate) name: String,
    pub(crate) ranges: Vec<Block>,
}

/// Whether JavaScript reads `c` as blank: white space (Zs, tab, vertical tab, form
/// feed, byte order mark) or a line terminator.
fn blank(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// What a line's first character is not: blank, or closing what came before.
fn leading(c: char) -> bool {
    blank(c) || matches!(c, '}' | ')' | ']' | ';' | ',')
}

/// Whether a line whose text from its first character is `text` holds code.
fn is_code(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        None => false,
        Some('/') => !matches!(chars.next(), Some('/' | '*')),
        Some('*') => chars.next().is_some_and(|c| !(blank(c) || c == '/' || c == '*')),
        Some(_) => true,
    }
}

fn utf16(text: &str) -> u64 {
    text.chars().map(|c| c.len_utf16() as u64).sum()
}

/// A script's lines of code, each with the UTF-16 offset of its first character,
/// ascending.
#[derive(Clone, Debug)]
pub(crate) struct Script {
    lines: Vec<u32>,
    points: Vec<u64>,
    /// The source's length, in UTF-16 code units.
    len: u64,
}

impl Script {
    pub(crate) fn new(source: &str) -> Script {
        let (mut lines, mut points) = (Vec::new(), Vec::new());
        let mut offset = 0u64;
        for (index, line) in source.split('\n').enumerate() {
            let Ok(number) = u32::try_from(index + 1) else {
                break;
            };
            let text = line.trim_start_matches(leading);
            let mut at = line.len() - text.len();
            // `) {`, a header's end, reads at its closer: V8 starts the block at `{`.
            if text.starts_with('{')
                && let Some((closer, _)) = line[..at].char_indices().rev().find(|&(_, c)| !blank(c))
            {
                at = closer;
            }
            if is_code(text) {
                lines.push(number);
                points.push(offset + utf16(&line[..at]));
            }
            offset += utf16(line) + 1;
        }
        Script { lines, points, len: offset.saturating_sub(1) }
    }

    /// The line numbers of the script's lines of code, ascending: what the indices
    /// [`counts`](Self::counts) and [`owners`](Self::owners) return refer to.
    pub(crate) fn lines(&self) -> &[u32] {
        &self.lines
    }

    /// Whether `function` is the script's top level (its module body): unnamed, and
    /// its own range is the whole script.
    pub(crate) fn is_top_level(&self, function: &Function) -> bool {
        function.name.is_empty()
            && function.ranges.first().is_some_and(|r| r.start == 0 && r.end >= self.len)
    }

    /// For each line of code inside some range of `functions`: its index in
    /// [`lines`](Self::lines) and the count of the innermost range around its first
    /// character (the shortest; of equal ones, the last), by index.
    pub(crate) fn counts(&self, functions: &[Function]) -> Vec<(usize, u64)> {
        let blocks: Vec<Block> = functions.iter().flat_map(|f| f.ranges.iter().copied()).collect();
        let spans: Vec<Option<(u64, u64)>> =
            blocks.iter().map(|b| Some((b.start, b.end))).collect();
        let mut order: Vec<usize> = (0..blocks.len()).collect();
        order.sort_by_key(|&k| (blocks[k].len(), Reverse(k)));
        self.first_containing(&spans, &order)
            .into_iter()
            .map(|(i, k)| (i, blocks[k].count))
            .collect()
    }

    /// For each line of code inside a function of `functions` other than the top
    /// level: its index in [`lines`](Self::lines) and the outermost such function
    /// around its first character (the longest; of equal ones, the first; never a
    /// synthetic one, named `<...>`), by index.
    pub(crate) fn owners(&self, functions: &[Function]) -> Vec<(usize, usize)> {
        let spans: Vec<Option<(u64, u64)>> = functions
            .iter()
            .map(|f| {
                let owns = !self.is_top_level(f) && !f.name.starts_with('<');
                f.ranges.first().filter(|_| owns).map(|r| (r.start, r.end))
            })
            .collect();
        let len = |k: usize| spans[k].map_or(0, |(s, e)| e.saturating_sub(s));
        let mut order: Vec<usize> = (0..spans.len()).collect();
        order.sort_by_key(|&k| (Reverse(len(k)), k));
        self.first_containing(&spans, &order)
    }

    /// For each line of code whose first non-blank character lies in one of `spans`
    /// (`[start, end)`), the first span in `order` around it: `(line index, span
    /// index)`, by line index.
    fn first_containing(
        &self,
        spans: &[Option<(u64, u64)>],
        order: &[usize],
    ) -> Vec<(usize, usize)> {
        let points = &self.points;
        let reach = |&(s, e): &(u64, u64)| {
            (points.partition_point(|&p| p < s), points.partition_point(|&p| p < e))
        };
        // The lines some span reaches, ascending, so the work is in what the spans
        // cover, not in the script's length.
        let mut reached: Vec<(usize, usize)> =
            spans.iter().flatten().map(reach).filter(|(lo, hi)| lo < hi).collect();
        reached.sort_unstable();
        let mut lines: Vec<usize> = Vec::new();
        for (lo, hi) in reached {
            let from = lines.last().map_or(lo, |&last| lo.max(last + 1));
            lines.extend(from..hi);
        }
        // `next[j]`: the first line at or after `j` (into `lines`) no span claimed yet.
        let mut next: Vec<usize> = (0..=lines.len()).collect();
        let mut owner: Vec<Option<usize>> = vec![None; lines.len()];
        for &k in order {
            let Some((s, e)) = spans[k] else {
                continue;
            };
            let mut j = find(&mut next, lines.partition_point(|&i| points[i] < s));
            while j < lines.len() && points[lines[j]] < e {
                owner[j] = Some(k);
                next[j] = j + 1;
                j = find(&mut next, j + 1);
            }
        }
        lines.into_iter().zip(owner).filter_map(|(i, k)| Some((i, k?))).collect()
    }
}

/// The root of `j` in the skip list `next`, compressing the path.
fn find(next: &mut [usize], j: usize) -> usize {
    let mut root = j;
    while next[root] != root {
        root = next[root];
    }
    let mut at = j;
    while next[at] != root {
        let up = next[at];
        next[at] = root;
        at = up;
    }
    root
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use {
        super::*,
        crate::{
            Config,
            Source,
            check,
        },
    };

    fn f(name: &str, ranges: &[(u64, u64, u64)]) -> Function {
        Function {
            name: name.into(),
            ranges: ranges.iter().map(|&(start, end, count)| Block { start, end, count }).collect(),
        }
    }

    /// Line -> count, as [`Script::counts`] says.
    fn line_counts(script: &Script, functions: &[Function]) -> BTreeMap<u32, u64> {
        script.counts(functions).into_iter().map(|(i, c)| (script.lines()[i], c)).collect()
    }

    /// The reference: for every line of the source, found the slow way, its first
    /// non-blank character, that character's UTF-16 offset by encoding everything
    /// before it, and the innermost range around it by looking at every range.
    fn reference(
        source: &str,
        functions: &[Function],
    ) -> (BTreeMap<u32, u64>, BTreeMap<u32, usize>) {
        let blocks: Vec<Block> = functions.iter().flat_map(|f| f.ranges.clone()).collect();
        let total = source.encode_utf16().count() as u64;
        let top = |f: &Function| {
            f.name.is_empty() && f.ranges.first().is_some_and(|r| r.start == 0 && r.end >= total)
        };
        let (mut counts, mut owners) = (BTreeMap::new(), BTreeMap::new());
        // JavaScript's white space and line terminators: Unicode's White_Space but
        // U+0085, and the byte order mark.
        let js_blank = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
        let mut start = 0;
        for (n, line) in source.split('\n').enumerate() {
            let number = n as u32 + 1;
            let first = line.char_indices().find(|&(_, c)| !js_blank(c) && !"})];,".contains(c));
            let line_start = start;
            start += line.len() + 1;
            let Some((at, c)) = first else {
                continue;
            };
            let rest = &line[at + c.len_utf8()..];
            // A `{` after closers reads at the last of them.
            let read = match line[..at].char_indices().rev().find(|&(_, d)| !js_blank(d)) {
                Some((closer, _)) if c == '{' => closer,
                _ => at,
            };
            let next = rest.chars().next();
            let comment = match c {
                '/' => matches!(next, Some('/' | '*')),
                '*' => next.is_none_or(|d| js_blank(d) || d == '/' || d == '*'),
                _ => false,
            };
            if comment {
                continue;
            }
            let offset = source[..line_start + read].encode_utf16().count() as u64;
            let inside = |b: &Block| b.start <= offset && offset < b.end;
            let mut best: Option<(u64, usize)> = None;
            for (k, b) in blocks.iter().enumerate() {
                if inside(b) && best.is_none_or(|(len, _)| b.end - b.start <= len) {
                    best = Some((b.end - b.start, k));
                }
            }
            if let Some((_, k)) = best {
                counts.insert(number, blocks[k].count);
            }
            // The longest function around it but the top level and synthetic ones.
            let mut outer: Option<(u64, usize)> = None;
            for (k, func) in functions.iter().enumerate() {
                if let Some(b) = func.ranges.first()
                    && !top(func)
                    && !func.name.starts_with('<')
                    && inside(b)
                    && outer.is_none_or(|(len, _)| b.end - b.start > len)
                {
                    outer = Some((b.end - b.start, k));
                }
            }
            if let Some((_, k)) = outer {
                owners.insert(number, k);
            }
        }
        (counts, owners)
    }

    const PIECES: &[&str] = &[
        "x",
        "} else {",
        "})",
        ") {",
        "  ) {",
        "{",
        "]",
        ") +",
        ";",
        ", z",
        "y = 1;",
        "if (a) { b(); }",
        "return 1;",
        "}",
        "};",
        "})",
        "// note",
        "/* a",
        "*/",
        " * doc",
        "*gen() {",
        "* 2",
        "**",
        "/",
        "/re/.test(s)",
        "é",
        "日本",
        "😀",
        "a😀b",
        "\u{2028}",
        "\u{feff}",
        "\u{a0}",
        "\u{3000}x",
        "\r",
        "\t",
        " ",
        "\u{85}",
        "'\u{10ffff}'",
    ];

    fn source(g: &mut Source) -> String {
        let lines = g.int(0usize..=12);
        let mut text = String::new();
        for i in 0..lines {
            if i > 0 {
                text.push('\n');
            }
            for _ in 0..g.int(0usize..=3) {
                text.push_str(g.pick(PIECES));
            }
        }
        text
    }

    /// Ranges as V8 nests them: a function's blocks inside it, child functions inside
    /// their parent, siblings apart; or, now and then, anything at all.
    fn functions(g: &mut Source, len: u64) -> Vec<Function> {
        let mut out = Vec::new();
        if g.bool_with(0.2) {
            for _ in 0..g.int(0usize..=6) {
                let ranges = (0..g.int(0usize..=3))
                    .map(|_| {
                        let start = g.int(0u64..=len + 2);
                        Block { start, end: g.int(0u64..=len + 2), count: g.int(0u64..=3) }
                    })
                    .collect();
                let name = g.pick(&["", "f", "<instance_members_initializer>"]).to_string();
                out.push(Function { name, ranges });
            }
            return out;
        }
        let top = g.bool();
        nest(g, &mut out, 0, len, top, 0);
        out
    }

    fn nest(g: &mut Source, out: &mut Vec<Function>, start: u64, end: u64, top: bool, depth: u32) {
        let count = g.int(0u64..=3);
        let mut ranges = vec![Block { start, end, count }];
        let mut children = Vec::new();
        let mut at = start;
        while at < end && depth < 4 && g.bool_with(0.6) {
            let s = g.int(at..=end);
            let e = g.int(s..=end);
            if g.bool() {
                children.push((s, e));
            } else {
                ranges.push(Block { start: s, end: e, count: g.int(0u64..=3) });
                // A block of a block.
                if s < e && g.bool_with(0.3) {
                    let s2 = g.int(s..=e);
                    ranges.push(Block { start: s2, end: g.int(s2..=e), count: g.int(0u64..=3) });
                }
            }
            at = e.max(s + 1);
        }
        let name = match (top, g.int(0u8..=5)) {
            (true, _) => String::new(),
            (false, 0) => "<static_initializer>".to_string(),
            (false, _) => format!("f{}", out.len()),
        };
        out.push(Function { name, ranges });
        for (s, e) in children {
            nest(g, out, s, e, false, depth + 1);
        }
    }

    fn case(g: &mut Source) -> (String, Vec<Function>) {
        let text = source(g);
        let len = text.encode_utf16().count() as u64;
        let functions = functions(g, len);
        (text, functions)
    }

    /// The mapper says what the reference says, over generated source text (non-ASCII,
    /// astral characters, odd blanks and line terminators, comments) and generated
    /// range trees: each line's count is the innermost range's at its first non-blank
    /// character, and its function the outermost one around it but the top level.
    #[test]
    fn lines_read_the_innermost_range_at_their_first_character() {
        let config = Config::default().seed(11).tests(3000).no_regressions();
        check(&config, case, |(text, functions)| {
            let script = Script::new(&text);
            let (counts, owners) = reference(&text, &functions);
            assert_eq!(line_counts(&script, &functions), counts, "counts of {text:?}");
            let got: BTreeMap<u32, usize> = script
                .owners(&functions)
                .into_iter()
                .map(|(i, k)| (script.lines()[i], k))
                .collect();
            assert_eq!(got, owners, "owners of {text:?}");
        })
        .assert_passed();
    }

    /// The case s4b found: a block that starts in the middle of a line, or ends in
    /// one, says nothing of the line's start; and an offset counts UTF-16 units.
    #[test]
    fn a_block_inside_a_line_does_not_mark_it() {
        let text = "function f(x) {\n  if (x) { return 1; }\n  return 2;\n}\n";
        let script = Script::new(text);
        assert_eq!(script.lines(), [1, 2, 3]);
        let body = f("f", &[(0, 53, 1), (25, 38, 0)]);
        // Line 2 starts outside the untaken `{ return 1; }`, line 3 inside the rest.
        assert_eq!(line_counts(&script, &[body]), BTreeMap::from([(1, 1), (2, 1), (3, 1)]));
        let taken = f("f", &[(0, 53, 1), (38, 52, 0)]);
        assert_eq!(line_counts(&script, &[taken]), BTreeMap::from([(1, 1), (2, 1), (3, 0)]));
        // A header over several lines: its `) {` ran even when the block did not.
        let text = "function f(a) {\n  if (\n    a\n  ) {\n    return 1;\n  }\n}\n";
        let script = Script::new(text);
        let (open, close) =
            (text.find("  ) {").unwrap() as u64 + 4, text.rfind("  }").unwrap() as u64 + 3);
        let header = f("f", &[(0, text.len() as u64 - 1, 1), (open, close, 0)]);
        let want = BTreeMap::from([(1, 1), (2, 1), (3, 1), (4, 1), (5, 0)]);
        assert_eq!(line_counts(&script, &[header]), want);
        // `é` is one UTF-16 unit but two bytes; `😀` two units and four bytes.
        let text = "'é😀';\nx;\n";
        let script = Script::new(text);
        let at = |o| f("g", &[(o, o + 1, 5)]);
        assert_eq!(line_counts(&script, &[at(7)]), BTreeMap::from([(2, 5)]));
        assert_eq!(line_counts(&script, &[at(10)]), BTreeMap::new(), "the byte offset of `x`");
        let top = f("", &[(0, 10, 1)]);
        assert!(script.is_top_level(&top));
        assert_eq!(script.owners(&[top, f("g", &[(7, 9, 1)])]), [(1, 1)]);
    }
}
