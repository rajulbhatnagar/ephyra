// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Reader for LLVM's coverage mapping: which source regions each profile
//! counter (or expression over counters) stands for.
//!
//! The compiler writes two sections into the binary: `__llvm_covmap` holds
//! one filenames table per compilation unit and `__llvm_covfun` one record
//! per function with its file ids, counter expressions and regions. They are
//! read from the running executable with the `object` crate because they are
//! not loaded into memory on ELF. Format versions 4 to 7 are understood.

use std::collections::HashMap;

use object::{
    Object,
    ObjectSection,
};

use super::model::{
    Counter,
    Kind,
    MappedFunction,
    Region,
    SourceMap,
};

/// A binary's coverage mapping as parsed, keyed by the profile name hash
/// and the structural hash shared with the profile data records.
#[derive(Debug, Default)]
pub(crate) struct Mapping {
    /// Every file name mentioned by any compilation unit.
    pub files: Vec<String>,
    functions: Vec<MappedFunction>,
    index: HashMap<(u64, u64), usize>,
    /// Function records left out, as their regions span more lines than a
    /// function, or what is left of the mapping's lines, may.
    pub skipped: usize,
}

impl Mapping {
    /// The mapping of the function with these profile hashes.
    pub fn function(&self, name_ref: u64, func_hash: u64) -> Option<&MappedFunction> {
        self.index.get(&(name_ref, func_hash)).map(|&i| &self.functions[i])
    }

    /// The profile hashes of every function.
    pub fn keys(&self) -> impl Iterator<Item = (u64, u64)> {
        self.index.keys().copied()
    }

    /// The source map of the functions with these `(name_ref, func_hash)`
    /// keys, in order: each function gets the mapping recorded under its
    /// key (the first, when the binary records one twice), or none.
    pub fn into_source_map(self, keys: impl IntoIterator<Item = (u64, u64)>) -> SourceMap {
        let of = keys.into_iter().map(|key| self.index.get(&key).copied()).collect();
        SourceMap::new(self.files, self.functions, of)
    }
}

/// The running executable's mapping; an error when the binary carries no
/// mapping sections or they cannot be parsed.
pub(crate) fn read_current_exe() -> Result<Mapping, String> {
    let path = std::env::current_exe().map_err(|e| e.to_string())?;
    let sections = read_binary(&path)?;
    match (sections.covmap, sections.covfun) {
        (Some(map), Some(fun)) => parse(&map, &fun),
        _ => Err("no coverage mapping sections".to_string()),
    }
}

/// The largest section read from a binary, in bytes.
const MAX_SECTION: u64 = 1 << 30;

/// The coverage sections of a binary, when it has them.
#[derive(Debug, Default)]
pub(crate) struct Sections {
    pub covmap: Option<Vec<u8>>,
    pub covfun: Option<Vec<u8>>,
    /// The profile names (`__llvm_prf_names`).
    pub names: Option<Vec<u8>>,
}

/// Read the coverage mapping and profile names sections of the binary at
/// `path`, and nothing else of it: only those sections are read from the
/// file, each up to [`MAX_SECTION`] bytes.
pub(crate) fn read_binary(path: &std::path::Path) -> Result<Sections, String> {
    // Not a FIFO, say, whose open would block.
    let regular =
        std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.is_file();
    if !regular {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cache = object::ReadCache::new(file);
    let binary = object::File::parse(&cache).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut sections = Sections::default();
    for section in binary.sections() {
        let name = section.name().unwrap_or("");
        let slot = if name.ends_with("llvm_covmap") || name.starts_with(".lcovmap") {
            &mut sections.covmap
        } else if name.ends_with("llvm_covfun") || name.starts_with(".lcovfun") {
            &mut sections.covfun
        } else if name.ends_with("llvm_prf_names") || name.starts_with(".lprfn") {
            &mut sections.names
        } else {
            continue;
        };
        if section.size() > MAX_SECTION {
            return Err(format!("{}: section {name} has {} bytes", path.display(), section.size()));
        }
        *slot = Some(section.data().map_err(|e| e.to_string())?.to_vec());
    }
    Ok(sections)
}

/// The most bytes of file names a mapping holds, over all its filenames
/// tables, inflated and joined to their compilation directories.
const MAX_FILENAMES: usize = 256 << 20;

/// The most items a count read from the sections reserves room for ahead:
/// more grow as they are read.
const MAX_RESERVE: usize = 4096;

/// The most lines one region may span (the grid and the line counts visit
/// each of its lines): a function with a region over more is left out.
pub(crate) const MAX_REGION_LINES: u64 = 1 << 20;
/// The most lines the regions of one function, and of a whole mapping, may
/// span in all (each region counts its lines plus one): what the line counts
/// of one function and the grid of all of them visit.
const MAX_FUNCTION_LINES: u64 = 1 << 22;
const MAX_MAPPING_LINES: u64 = 1 << 27;

/// Parse the two sections. They need not be trusted (the binary of a worker,
/// say): sizes and counts are checked against the bytes they describe, the
/// filenames tables inflate to at most their declared size, and the file
/// names take at most [`MAX_FILENAMES`] bytes in all; anything else is an
/// error. A function is left out, and counted in [`Mapping::skipped`], when
/// a region of it spans more than [`MAX_REGION_LINES`] lines, or its regions
/// more than [`MAX_FUNCTION_LINES`] in all, or than what is left of
/// [`MAX_MAPPING_LINES`] for the functions kept.
pub(crate) fn parse(covmap: &[u8], covfun: &[u8]) -> Result<Mapping, String> {
    let mut mapping = Mapping::default();
    // filenames_ref -> indices into mapping.files
    let mut tables: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut budget = MAX_FILENAMES;
    let mut lines = MAX_MAPPING_LINES;
    let mut pos = 0;
    while pos + 16 <= covmap.len() {
        let filenames_size = u32_at(covmap, pos + 4)? as usize;
        let version = u32_at(covmap, pos + 12)?;
        if version < 3 {
            return Err(format!("coverage mapping version {} is not supported", version + 1));
        }
        let blob =
            covmap.get(pos + 16..pos + 16 + filenames_size).ok_or("truncated filenames table")?;
        let filenames_ref = super::names::name_ref(blob);
        let names = decode_filenames(blob, version, &mut budget)?;
        let base = mapping.files.len();
        mapping.files.extend(names);
        tables.insert(filenames_ref, (base..mapping.files.len()).collect());
        pos = align8(pos + 16 + filenames_size);
    }
    let mut pos = 0;
    while pos + 28 <= covfun.len() {
        let name_ref = u64_at(covfun, pos)?;
        let data_len = u32_at(covfun, pos + 8)? as usize;
        let func_hash = u64_at(covfun, pos + 12)?;
        let filenames_ref = u64_at(covfun, pos + 20)?;
        let data = covfun.get(pos + 28..pos + 28 + data_len).ok_or("truncated function record")?;
        pos = align8(pos + 28 + data_len);
        let Some(table) = tables.get(&filenames_ref) else {
            continue;
        };
        let Some(function) = decode_function(data, table, &mut lines)? else {
            mapping.skipped += 1;
            continue;
        };
        mapping.index.entry((name_ref, func_hash)).or_insert(mapping.functions.len());
        mapping.functions.push(function);
    }
    Ok(mapping)
}

/// The file names of a filenames table, charged to `budget`, the bytes of
/// file names the mapping may still hold.
fn decode_filenames(blob: &[u8], version: u32, budget: &mut usize) -> Result<Vec<String>, String> {
    let over = |what: &str| format!("the file names take more than {MAX_FILENAMES} bytes ({what})");
    let (count, pos) = uleb(blob, 0)?;
    let (uncompressed_len, pos) = uleb(blob, pos)?;
    let (compressed_len, pos) = uleb(blob, pos)?;
    let raw: Vec<u8> = if compressed_len > 0 {
        let declared = usize::try_from(uncompressed_len)
            .ok()
            .filter(|&n| n <= *budget)
            .ok_or_else(|| over(&format!("a table of {uncompressed_len}")))?;
        let packed = span(blob, pos, compressed_len).ok_or("truncated filenames")?;
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packed, declared)
            .map_err(|e| format!("filenames inflate: {e:?}"))?
    } else {
        blob.get(pos..).ok_or("truncated filenames")?.to_vec()
    };
    *budget = budget.checked_sub(raw.len()).ok_or_else(|| over("inflated"))?;
    // Each name takes at least a byte, its length.
    let mut names = Vec::with_capacity(bounded(count, raw.len()));
    let mut at = 0;
    for _ in 0..count {
        let (len, next) = uleb(&raw, at)?;
        let bytes = span(&raw, next, len).ok_or("truncated file name")?;
        // The grid opens these paths, so preserve literal backslashes on Unix.
        let name = String::from_utf8_lossy(bytes);
        names.push(if cfg!(windows) { name.replace('\\', "/") } else { name.into_owned() });
        at = next + bytes.len();
    }
    // Version 6 and later put the compilation directory first and store
    // the other names relative to it when they are not absolute.
    if version >= 5 && !names.is_empty() {
        let dir = names[0].clone();
        for name in names.iter_mut().skip(1) {
            let absolute = name.starts_with('/') || name.as_bytes().get(1) == Some(&b':');
            if !absolute && !dir.is_empty() {
                let dir = dir.trim_end_matches('/');
                *budget = budget.checked_sub(dir.len() + 1).ok_or_else(|| over("joined"))?;
                *name = format!("{dir}/{name}");
            }
        }
    }
    Ok(names)
}

fn decode_counter(encoded: u64) -> Result<Counter, String> {
    let id = u32::try_from(encoded >> 2).map_err(|_| "counter id out of range")?;
    Ok(match encoded & 3 {
        0 => Counter::Zero,
        1 => Counter::Ref(id),
        2 => Counter::Sub(id),
        _ => Counter::Add(id),
    })
}

/// One function record's regions; the lines they span are charged to
/// `lines`, what the mapping may still span. `None` when they span more
/// than a function or what is left may.
fn decode_function(
    data: &[u8],
    table: &[usize],
    lines: &mut u64,
) -> Result<Option<MappedFunction>, String> {
    let mut own = MAX_FUNCTION_LINES;
    let (file_count, mut pos) = uleb(data, 0)?;
    // Each file id and each expression operand takes at least a byte.
    let mut files = Vec::with_capacity(bounded(file_count, data.len()));
    for _ in 0..file_count {
        let (index, next) = uleb(data, pos)?;
        pos = next;
        files.push(*table.get(index as usize).ok_or("file id out of range")?);
    }
    let (expression_count, next) = uleb(data, pos)?;
    pos = next;
    let mut expressions = Vec::with_capacity(bounded(expression_count, data.len() / 2));
    for _ in 0..expression_count {
        let (lhs, next) = uleb(data, pos)?;
        let (rhs, next) = uleb(data, next)?;
        pos = next;
        expressions.push((decode_counter(lhs)?, decode_counter(rhs)?));
    }
    let mut regions = Vec::new();
    for &file in &files {
        let (region_count, next) = uleb(data, pos)?;
        pos = next;
        let mut line = 0u64;
        for _ in 0..region_count {
            let (encoded, next) = uleb(data, pos)?;
            pos = next;
            let (mut kind, counter, false_counter) = if encoded & 3 != 0 {
                (Kind::Code, decode_counter(encoded)?, Counter::Zero)
            } else if encoded & 4 != 0 {
                (Kind::Expansion, Counter::Zero, Counter::Zero)
            } else {
                match encoded >> 3 {
                    0 => (Kind::Code, Counter::Zero, Counter::Zero),
                    2 => (Kind::Skipped, Counter::Zero, Counter::Zero),
                    4 | 6 => {
                        let (c, next) = uleb(data, pos)?;
                        let (c2, next) = uleb(data, next)?;
                        pos = next;
                        if encoded >> 3 == 6 {
                            for _ in 0..3 {
                                let (_, next) = uleb(data, pos)?;
                                pos = next;
                            }
                        }
                        (Kind::Branch, decode_counter(c)?, decode_counter(c2)?)
                    },
                    5 => {
                        for _ in 0..2 {
                            let (_, next) = uleb(data, pos)?;
                            pos = next;
                        }
                        (Kind::Decision, Counter::Zero, Counter::Zero)
                    },
                    other => return Err(format!("unknown region kind {other}")),
                }
            };
            let (line_delta, next) = uleb(data, pos)?;
            let (start_col, next) = uleb(data, next)?;
            let (num_lines, next) = uleb(data, next)?;
            let (end_col, next) = uleb(data, next)?;
            pos = next;
            line = line.checked_add(line_delta).ok_or("region line out of range")?;
            // Charged to the mapping only once the function is kept.
            if num_lines > MAX_REGION_LINES {
                return Ok(None);
            }
            match own.checked_sub(num_lines + 1) {
                Some(left) => own = left,
                None => return Ok(None),
            }
            let end_line = line.checked_add(num_lines).map(u32::try_from);
            let (Ok(start_line), Some(Ok(end_line))) = (u32::try_from(line), end_line) else {
                return Err("region line out of range".to_string());
            };
            let mut end_col = end_col as u32;
            if end_col & (1 << 31) != 0 {
                kind = Kind::Gap;
                end_col &= !(1 << 31);
            }
            let (start_col, end_col) = if start_col == 0 && end_col == 0 {
                (1, u32::MAX)
            } else {
                (start_col as u32, end_col)
            };
            regions.push(Region {
                kind,
                file,
                start_line,
                start_col,
                end_line,
                end_col,
                counter,
                false_counter,
            });
        }
    }
    match lines.checked_sub(MAX_FUNCTION_LINES - own) {
        Some(left) => *lines = left,
        None => return Ok(None),
    }
    Ok(Some(MappedFunction { expressions, regions }))
}

/// The ULEB128 integer at `pos` and the position after it.
pub(crate) fn uleb(bytes: &[u8], mut pos: usize) -> Result<(u64, usize), String> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(pos).ok_or("truncated integer")?;
        pos += 1;
        if shift < 64 {
            value |= u64::from(byte & 0x7f) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
    }
}

/// `count` items, each taking at least one of `room` bytes: a capacity that
/// a corrupt count cannot inflate, and at most [`MAX_RESERVE`].
fn bounded(count: u64, room: usize) -> usize {
    usize::try_from(count).map_or(room, |n| n.min(room)).min(MAX_RESERVE)
}

/// The `len` bytes of `bytes` at `pos`, when they are there.
fn span(bytes: &[u8], pos: usize, len: u64) -> Option<&[u8]> {
    let len = usize::try_from(len).ok()?;
    bytes.get(pos..pos.checked_add(len)?)
}

fn u32_at(bytes: &[u8], pos: usize) -> Result<u32, String> {
    let slice = bytes.get(pos..pos + 4).ok_or("truncated header")?;
    Ok(u32::from_le_bytes(slice.try_into().expect("4 bytes")))
}

fn u64_at(bytes: &[u8], pos: usize) -> Result<u64, String> {
    let slice = bytes.get(pos..pos + 8).ok_or("truncated header")?;
    Ok(u64::from_le_bytes(slice.try_into().expect("8 bytes")))
}

fn align8(pos: usize) -> usize {
    (pos + 7) & !7
}

#[cfg(test)]
#[allow(clippy::identity_op)] // `(id << 2) | tag` spells out the encoding
mod tests {
    use super::*;

    fn put_uleb(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn filenames_blob(names: &[&str]) -> Vec<u8> {
        let mut raw = Vec::new();
        for name in names {
            put_uleb(&mut raw, name.len() as u64);
            raw.extend_from_slice(name.as_bytes());
        }
        let mut blob = Vec::new();
        put_uleb(&mut blob, names.len() as u64);
        put_uleb(&mut blob, raw.len() as u64);
        put_uleb(&mut blob, 0);
        blob.extend(raw);
        blob
    }

    /// One compilation unit (version 7, working dir + one file) and one
    /// function with counters c0, c1, the expression c0 - c1, a code region
    /// on c0, a code region on the expression and a branch (c1, expr).
    fn sample() -> (Vec<u8>, Vec<u8>) {
        let blob = filenames_blob(&["/work", "src/lib.rs"]);
        let mut covmap = Vec::new();
        covmap.extend_from_slice(&0u32.to_le_bytes());
        covmap.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        covmap.extend_from_slice(&0u32.to_le_bytes());
        covmap.extend_from_slice(&6u32.to_le_bytes());
        covmap.extend(&blob);
        let filenames_ref = super::super::names::name_ref(&blob);

        let mut data = Vec::new();
        put_uleb(&mut data, 1); // one file
        put_uleb(&mut data, 1); // file id 1 = src/lib.rs
        put_uleb(&mut data, 1); // one expression
        put_uleb(&mut data, (0 << 2) | 1); // c0
        put_uleb(&mut data, (1 << 2) | 1); // c1
        put_uleb(&mut data, 3); // three regions in the file
        // code region on c0: lines 10..12, cols 1..2
        put_uleb(&mut data, (0 << 2) | 1);
        put_uleb(&mut data, 10);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 2);
        put_uleb(&mut data, 2);
        // code region on expr 0 (subtract): line 11 (delta 1), whole line
        put_uleb(&mut data, (0 << 2) | 2);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 0);
        put_uleb(&mut data, 0);
        put_uleb(&mut data, 0);
        // branch region (true c1, false expr0) at line 11 (delta 0), gap bit set on end col
        put_uleb(&mut data, 4 << 3);
        put_uleb(&mut data, (1 << 2) | 1);
        put_uleb(&mut data, (0 << 2) | 2);
        put_uleb(&mut data, 0);
        put_uleb(&mut data, 5);
        put_uleb(&mut data, 0);
        put_uleb(&mut data, 9 | (1 << 31));

        let mut covfun = Vec::new();
        covfun.extend_from_slice(&0x1111u64.to_le_bytes());
        covfun.extend_from_slice(&(data.len() as u32).to_le_bytes());
        covfun.extend_from_slice(&0x2222u64.to_le_bytes());
        covfun.extend_from_slice(&filenames_ref.to_le_bytes());
        covfun.extend(&data);
        while covfun.len() % 8 != 0 {
            covfun.push(0);
        }
        (covmap, covfun)
    }

    #[test]
    fn parses_files_functions_and_regions() {
        let (covmap, covfun) = sample();
        let mapping = parse(&covmap, &covfun).unwrap();
        assert_eq!(mapping.files, ["/work", "/work/src/lib.rs"]);
        assert_eq!(mapping.functions.len(), 1);
        let f = mapping.function(0x1111, 0x2222).expect("joined by hashes");
        assert!(mapping.function(0x1111, 0x2223).is_none());
        assert_eq!(f.expressions, [(Counter::Ref(0), Counter::Ref(1))]);
        assert_eq!(f.regions.len(), 3);
        let r = &f.regions[0];
        assert_eq!(
            (r.kind, r.file, r.start_line, r.start_col, r.end_line, r.end_col),
            (Kind::Code, 1, 10, 1, 12, 2)
        );
        assert_eq!(r.counter, Counter::Ref(0));
        let r = &f.regions[1];
        assert_eq!(
            (r.kind, r.start_line, r.start_col, r.end_line, r.end_col),
            (Kind::Code, 11, 1, 11, u32::MAX)
        );
        assert_eq!(r.counter, Counter::Sub(0));
        let r = &f.regions[2];
        assert_eq!((r.kind, r.start_line, r.start_col, r.end_col), (Kind::Gap, 11, 5, 9));
        assert_eq!((r.counter, r.false_counter), (Counter::Ref(1), Counter::Sub(0)));

        let values = [5, 2];
        // Lines 10 and 12 are covered only by the outer region (5); line 11
        // by the inner whole-line region on the expression (5 - 2 = 3); the
        // gap-marked region on line 11 does not count.
        let lines = f.line_counts(&values);
        assert_eq!(lines[&(1, 10)], 5);
        assert_eq!(lines[&(1, 12)], 5);
        assert_eq!(lines[&(1, 11)], 3, "innermost region wins");
        assert_eq!(f.line_counts(&[5, 0])[&(1, 11)], 5);
        assert_eq!(f.eval(f.regions[0].counter, &values), 5);
        assert_eq!(f.eval(f.regions[1].counter, &values), 3);
        assert_eq!(f.eval(f.regions[2].counter, &values), 2);
        assert_eq!(f.eval(Counter::Add(0), &values), 7);
        assert_eq!(f.eval(Counter::Sub(0), &[1, 4]), 0, "differences saturate");
    }

    #[cfg(windows)]
    #[test]
    fn windows_file_names_get_forward_slashes() {
        let blob = filenames_blob(&[r"D:\work\", r"src\lib.rs", r"C:\dep\src\lib.rs"]);
        let names = decode_filenames(&blob, 6, &mut { MAX_FILENAMES }).unwrap();
        assert_eq!(names, ["D:/work/", "D:/work/src/lib.rs", "C:/dep/src/lib.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslashes_in_file_names_survive() {
        let blob = filenames_blob(&["/work", r"src/a\b.rs", "src/a/b.rs"]);
        let names = decode_filenames(&blob, 6, &mut { MAX_FILENAMES }).unwrap();
        assert_eq!(names, ["/work", r"/work/src/a\b.rs", "/work/src/a/b.rs"]);
    }

    #[test]
    fn rejects_old_versions_and_truncation() {
        let (mut covmap, covfun) = sample();
        covmap[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse(&covmap, &covfun).unwrap_err().contains("version 2"));
        let (covmap, covfun) = sample();
        assert!(parse(&covmap, &covfun[..covfun.len() - 9]).is_err());
    }

    /// The sections come from a binary that need not be trusted: counts that
    /// promise more than the bytes hold, a filenames table that inflates past
    /// its size, a region that spans every line, and sizes that overflow are
    /// errors, not panics or allocations of what they promise.
    #[test]
    fn untrusted_sizes_are_errors() {
        let covmap_of = |blob: &[u8]| {
            let mut covmap = Vec::new();
            covmap.extend_from_slice(&0u32.to_le_bytes());
            covmap.extend_from_slice(&(blob.len() as u32).to_le_bytes());
            covmap.extend_from_slice(&0u32.to_le_bytes());
            covmap.extend_from_slice(&6u32.to_le_bytes());
            covmap.extend(blob);
            covmap
        };
        // A table of u64::MAX names.
        let mut blob = Vec::new();
        put_uleb(&mut blob, u64::MAX);
        put_uleb(&mut blob, 1);
        put_uleb(&mut blob, 0);
        blob.push(0);
        assert!(parse(&covmap_of(&blob), &[]).is_err());
        // A table declaring 16 bytes that inflate to 8 MiB.
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&vec![1u8; 8 << 20], 10);
        let mut blob = Vec::new();
        put_uleb(&mut blob, 1);
        put_uleb(&mut blob, 16);
        put_uleb(&mut blob, compressed.len() as u64);
        blob.extend(&compressed);
        assert!(parse(&covmap_of(&blob), &[]).is_err());
        // A table declaring u64::MAX bytes, and one whose compressed size overflows.
        for (uncompressed, packed) in [(u64::MAX, compressed.len() as u64), (16, u64::MAX)] {
            let mut blob = Vec::new();
            put_uleb(&mut blob, 1);
            put_uleb(&mut blob, uncompressed);
            put_uleb(&mut blob, packed);
            blob.extend(&compressed);
            assert!(parse(&covmap_of(&blob), &[]).is_err());
        }
        // A compilation directory of 1 MiB joined to 300 names: 300 MiB of names.
        let mut blob = Vec::new();
        put_uleb(&mut blob, 301);
        put_uleb(&mut blob, 0);
        put_uleb(&mut blob, 0);
        put_uleb(&mut blob, 1 << 20);
        blob.resize(blob.len() + (1 << 20), b'd');
        for _ in 0..300 {
            put_uleb(&mut blob, 1);
            blob.push(b'x');
        }
        let why = parse(&covmap_of(&blob), &[]).unwrap_err();
        assert!(why.contains("joined"), "{why}");
        // A name whose length overflows.
        let mut blob = Vec::new();
        put_uleb(&mut blob, 1);
        put_uleb(&mut blob, 11);
        put_uleb(&mut blob, 0);
        put_uleb(&mut blob, u64::MAX);
        blob.push(b'x');
        assert!(parse(&covmap_of(&blob), &[]).is_err());

        let (covmap, _) = sample();
        let filenames_ref =
            super::super::names::name_ref(&filenames_blob(&["/work", "src/lib.rs"]));
        let covfun_of = |data: &[u8]| {
            let mut covfun = Vec::new();
            covfun.extend_from_slice(&0x1111u64.to_le_bytes());
            covfun.extend_from_slice(&(data.len() as u32).to_le_bytes());
            covfun.extend_from_slice(&0x2222u64.to_le_bytes());
            covfun.extend_from_slice(&filenames_ref.to_le_bytes());
            covfun.extend(data);
            covfun
        };
        // u64::MAX files, then u64::MAX expressions.
        let mut data = Vec::new();
        put_uleb(&mut data, u64::MAX);
        put_uleb(&mut data, 1);
        assert!(parse(&covmap, &covfun_of(&data)).is_err());
        let mut data = Vec::new();
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, u64::MAX);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 1);
        assert!(parse(&covmap, &covfun_of(&data)).is_err());
        // Expressions that double at every level evaluate in bounded time.
        let mut data = Vec::new();
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 64);
        put_uleb(&mut data, (0 << 2) | 1);
        put_uleb(&mut data, (0 << 2) | 1);
        for e in 0..63u64 {
            put_uleb(&mut data, (e << 2) | 3);
            put_uleb(&mut data, (e << 2) | 3);
        }
        put_uleb(&mut data, 1);
        put_uleb(&mut data, (63 << 2) | 3);
        for v in [1, 1, 0, 2] {
            put_uleb(&mut data, v);
        }
        let mapping = parse(&covmap, &covfun_of(&data)).unwrap();
        let f = &mapping.functions[0];
        let started = std::time::Instant::now();
        // Each level doubles 1: 2^64, saturated, not a count cut short.
        assert_eq!(f.line_counts(&[1]).into_values().max(), Some(u64::MAX));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // A region over four billion lines leaves its function out; line numbers
        // that overflow are errors.
        for (line_delta, num_lines) in [(1, u64::from(u32::MAX)), (u64::MAX, 0), (u64::MAX, 1)] {
            let mut data = Vec::new();
            put_uleb(&mut data, 1);
            put_uleb(&mut data, 1);
            put_uleb(&mut data, 0);
            put_uleb(&mut data, 2);
            for _ in 0..2 {
                put_uleb(&mut data, 1);
                put_uleb(&mut data, line_delta);
                put_uleb(&mut data, 1);
                put_uleb(&mut data, num_lines);
                put_uleb(&mut data, 2);
            }
            match parse(&covmap, &covfun_of(&data)) {
                Ok(m) => assert!(num_lines > MAX_REGION_LINES && m.skipped == 1, "{num_lines}"),
                Err(_) => assert_eq!(line_delta, u64::MAX),
            }
        }
        // 4096 regions of 2^20 lines each, over every line: more than a function
        // spans, so the function is left out and the mapping kept.
        let mut data = Vec::new();
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 1);
        put_uleb(&mut data, 0);
        put_uleb(&mut data, 4096);
        for _ in 0..4096 {
            put_uleb(&mut data, 1);
            put_uleb(&mut data, 1 << 20);
            put_uleb(&mut data, 1);
            put_uleb(&mut data, 1 << 20);
            put_uleb(&mut data, 2);
        }
        let mapping = parse(&covmap, &covfun_of(&data)).unwrap();
        assert_eq!((mapping.functions.len(), mapping.skipped), (0, 1));
        // 48 such functions, then one of three regions of 2^20 lines: what the 48
        // were left out for is not charged to the mapping, so the last one is kept.
        let mut covfun = Vec::new();
        for _ in 0..48 {
            covfun.extend(covfun_of(&data));
            covfun.resize(covfun.len().next_multiple_of(8), 0);
        }
        let mut small = Vec::new();
        for v in [1, 1, 0, 3] {
            put_uleb(&mut small, v);
        }
        for _ in 0..3 {
            for v in [1, 1 << 20, 1, 1 << 20, 2] {
                put_uleb(&mut small, v);
            }
        }
        covfun.extend(covfun_of(&small));
        let mapping = parse(&covmap, &covfun).unwrap();
        assert_eq!((mapping.functions.len(), mapping.skipped), (1, 48));
    }

    #[cfg(ephyra_instrumented)]
    #[test]
    fn the_test_binary_maps_its_instrumented_functions() {
        let model = super::super::in_process::model().expect("the in-process model");
        assert!(model.map().is_some(), "instrumented binaries carry a mapping");
        let functions = model.functions();
        let joined = (0..functions.len()).filter(|&i| model.mapped(i).is_some()).count();
        assert!(joined * 10 >= functions.len() * 9, "{joined} of {} joined", functions.len());
        let this = functions
            .iter()
            .position(|f| f.name.contains("mapping::parse"))
            .expect("this module is instrumented");
        let mapped = model.mapped(this).unwrap();
        let files = model.map().unwrap().files();
        assert!(mapped.regions.iter().any(|r| files[r.file].ends_with("coverage/mapping.rs")));
    }
}
