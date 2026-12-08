// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Counter snapshots and function records read from the profile runtime.

use std::{
    ops::Range,
    sync::OnceLock,
};

use super::model::{
    Delta,
    Function,
};

/// Whether this binary was built with `-C instrument-coverage` and the
/// profile runtime is linked in.
pub fn available() -> bool {
    cfg!(ephyra_instrumented)
}

/// The counter section (or a window of it) at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    offset: usize,
    counters: Vec<u64>,
}

impl Snapshot {
    /// Number of counters in the binary.
    pub fn len(&self) -> usize {
        self.counters.len()
    }

    /// Whether the binary has no counters (always true when uninstrumented).
    pub fn is_empty(&self) -> bool {
        self.counters.is_empty()
    }

    /// The counter values.
    pub fn counters(&self) -> &[u64] {
        &self.counters
    }

    /// Counters that increased between `self` and `later` (both must cover
    /// the same window). Indices are absolute counter indices.
    pub fn delta(&self, later: &Snapshot) -> Delta {
        let hits = self
            .counters
            .iter()
            .zip(&later.counters)
            .enumerate()
            .filter(|(_, (before, after))| after > before)
            .map(|(index, (before, after))| (self.offset + index, after - before))
            .collect();
        Delta::from_sorted(hits)
    }
}

/// Keep the profile runtime from writing `default_<hash>_<pid>.profraw`
/// into the working directory when this process exits, unless someone
/// asked for a file by setting `LLVM_PROFILE_FILE` (as `cargo llvm-cov`
/// does). Opt-in: ephyra never calls it for you, because a profile
/// someone else is waiting for would silently vanish. Call it from any test
/// when the suite is instrumented only for ephyra's sake; the
/// `[env]` setting described in the [module docs](crate::coverage) is the
/// broader fix. A no-op when uninstrumented, and
/// [`Config::coverage.profraw_dir`](crate::Config) is unaffected.
pub fn suppress_default_dump() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        let asked = std::env::var_os("LLVM_PROFILE_FILE").is_some_and(|v| !v.is_empty());
        if !asked {
            runtime::set_dumped();
        }
    });
}

/// Every instrumented function in the binary, from the profile data records
/// and the names section. Built once per process.
#[derive(Debug)]
pub struct Functions {
    functions: Vec<Function>,
    /// Per function, the profile name hash and the structural hash that
    /// key it in the coverage mapping.
    keys: Vec<(u64, u64)>,
}

impl Functions {
    /// The instrumented functions, or an empty list when uninstrumented.
    pub fn get() -> &'static Functions {
        static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
        FUNCTIONS.get_or_init(|| {
            let (functions, keys) = runtime::functions().into_iter().unzip();
            Functions { functions, keys }
        })
    }

    /// All functions.
    pub fn all(&self) -> &[Function] {
        &self.functions
    }

    /// Functions whose demangled name starts with `prefix` (a crate name,
    /// or `crate::module`; a C++ namespace), the file prefix of a local
    /// C++ function aside.
    pub fn in_crate<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a Function> + 'a {
        self.functions.iter().filter(move |f| {
            f.path.starts_with(prefix) && f.path[prefix.len()..].starts_with("::")
                || f.path.trim_start_matches('<').starts_with(prefix)
        })
    }

    /// Functions touched by `delta`.
    pub fn reached<'a>(&'a self, delta: &'a Delta) -> impl Iterator<Item = &'a Function> + 'a {
        self.functions.iter().filter(|f| delta.hits().iter().any(|(i, _)| f.counters.contains(i)))
    }

    /// The mapping keys of [`all`](Functions::all), in the same order.
    pub(crate) fn keys(&self) -> &[(u64, u64)] {
        &self.keys
    }
}

/// A snapshot of the whole counter section, or `None` when uninstrumented.
pub fn snapshot() -> Option<Snapshot> {
    runtime::counters(None).map(|counters| Snapshot { offset: 0, counters })
}

/// A snapshot of the counters in `range` only; cheaper than the whole
/// section when only one crate matters.
pub(crate) fn snapshot_range(range: &Range<usize>) -> Option<Snapshot> {
    runtime::counters(Some(range.clone()))
        .map(|counters| Snapshot { offset: range.start, counters })
}

/// A profraw image of the process's counters, for `llvm-profdata` and
/// `llvm-cov`. `None` when uninstrumented.
pub fn profraw_image() -> Option<Vec<u8>> {
    runtime::profraw()
}

/// The only unsafe code in the crate: FFI into the LLVM profile runtime and
/// reads of its static sections, whose layout is fixed by compiler-rt.
#[cfg(ephyra_instrumented)]
#[allow(unsafe_code)]
mod runtime {
    /// Mark the profile as already written so the exit handler skips it.
    pub fn set_dumped() {
        unsafe { __llvm_profile_set_dumped() }
    }

    use std::sync::atomic::{
        AtomicU64,
        Ordering,
    };

    use super::Function;

    unsafe extern "C" {
        fn __llvm_profile_set_dumped();
        fn __llvm_profile_begin_counters() -> *mut u8;
        fn __llvm_profile_end_counters() -> *mut u8;
        fn __llvm_profile_begin_data() -> *const u8;
        fn __llvm_profile_end_data() -> *const u8;
        fn __llvm_profile_begin_names() -> *const u8;
        fn __llvm_profile_end_names() -> *const u8;
        fn __llvm_profile_counter_entry_size() -> usize;
        fn __llvm_profile_get_size_for_buffer() -> u64;
        fn __llvm_profile_write_buffer(buffer: *mut u8) -> i32;
    }

    /// Layouts of a `__llvm_profile_data` record: its size and the offset of
    /// `NumCounters`. `NameRef`, `FuncHash` and the relative `CounterPtr`
    /// lead every layout. LLVM 23 (rustc 1.99) added an 8-byte field before
    /// `NumCounters`; LLVM 20 to 22 records are 64 bytes.
    const LAYOUTS: [(usize, usize); 2] = [(72, 56), (64, 48)];

    /// The layout under which the data section divides into whole records
    /// whose `NameRef`s are names in the names section, judged on the first
    /// records; `None` when no layout fits.
    fn layout(
        records: &[u8],
        by_ref: &std::collections::HashMap<u64, &str>,
    ) -> Option<(usize, usize)> {
        LAYOUTS
            .iter()
            .copied()
            .filter(|(size, _)| !records.is_empty() && records.len() % size == 0)
            .map(|(size, num_counters_at)| {
                let resolved = records
                    .chunks_exact(size)
                    .take(64)
                    .filter(|r| {
                        by_ref
                            .contains_key(&u64::from_le_bytes(r[0..8].try_into().expect("8 bytes")))
                    })
                    .count();
                (resolved, size, num_counters_at)
            })
            .filter(|(resolved, ..)| *resolved > 0)
            .max_by_key(|(resolved, ..)| *resolved)
            .map(|(_, size, num_counters_at)| (size, num_counters_at))
    }

    pub(super) fn counters(range: Option<std::ops::Range<usize>>) -> Option<Vec<u64>> {
        // SAFETY: the profile runtime owns a contiguous, process-lifetime
        // counter section; the compiler increments its entries atomically.
        unsafe {
            if __llvm_profile_counter_entry_size() != 8 {
                return None;
            }
            let begin = __llvm_profile_begin_counters();
            let end = __llvm_profile_end_counters();
            let count = end.offset_from(begin).max(0) as usize / 8;
            let slice = std::slice::from_raw_parts(begin as *const AtomicU64, count);
            let range = range.map_or(0..count, |r| r.start.min(count)..r.end.min(count));
            Some(slice[range].iter().map(|c| c.load(Ordering::Relaxed)).collect())
        }
    }

    pub(super) fn profraw() -> Option<Vec<u8>> {
        // SAFETY: write_buffer fills exactly get_size_for_buffer bytes.
        unsafe {
            let size = __llvm_profile_get_size_for_buffer() as usize;
            let mut buffer = vec![0u8; size];
            if __llvm_profile_write_buffer(buffer.as_mut_ptr()) != 0 {
                return None;
            }
            Some(buffer)
        }
    }

    pub(super) fn functions() -> Vec<(Function, (u64, u64))> {
        // SAFETY: the data and names sections are static, contiguous, and
        // laid out as documented in compiler-rt's InstrProfData.inc.
        let (records, names, counters_base) = unsafe {
            let begin = __llvm_profile_begin_data();
            let end = __llvm_profile_end_data();
            let len = end.offset_from(begin).max(0) as usize;
            let records = std::slice::from_raw_parts(begin, len);
            let nb = __llvm_profile_begin_names();
            let ne = __llvm_profile_end_names();
            let names = std::slice::from_raw_parts(nb, ne.offset_from(nb).max(0) as usize);
            (records, names, __llvm_profile_begin_counters() as usize)
        };
        let names = super::super::names::parse(names);
        let by_ref = super::super::names::by_ref(&names);
        let Some((record_size, num_counters_at)) = layout(records, &by_ref) else {
            return Vec::new();
        };
        let mut functions = Vec::with_capacity(records.len() / record_size);
        for (index, record) in records.chunks_exact(record_size).enumerate() {
            let name_ref = u64::from_le_bytes(record[0..8].try_into().expect("8 bytes"));
            let func_hash = u64::from_le_bytes(record[8..16].try_into().expect("8 bytes"));
            let counter_ptr = i64::from_le_bytes(record[16..24].try_into().expect("8 bytes"));
            let num_counters = u32::from_le_bytes(
                record[num_counters_at..num_counters_at + 4].try_into().expect("4 bytes"),
            ) as usize;
            let record_addr = unsafe { __llvm_profile_begin_data() as usize } + index * record_size;
            let counter_addr = (record_addr as i64 + counter_ptr) as usize;
            if counter_addr < counters_base || num_counters == 0 {
                continue;
            }
            let start = (counter_addr - counters_base) / 8;
            functions.push((
                Function {
                    name: String::new(),
                    symbol: by_ref
                        .get(&name_ref)
                        .map_or_else(|| format!("<unknown {name_ref:#x}>"), |n| n.to_string()),
                    base: String::new(),
                    path: String::new(),
                    key: Some((name_ref, func_hash)),
                    counters: start..start + num_counters,
                },
                (name_ref, func_hash),
            ));
        }
        let records: Vec<(u64, u64, &str)> = functions
            .iter()
            .map(|(f, (name_ref, func_hash))| (*name_ref, *func_hash, f.symbol.as_str()))
            .collect();
        let readable = super::super::names::readable_all(&records);
        for ((f, _), r) in functions.iter_mut().zip(readable) {
            (f.name, f.base, f.path) = (r.name, r.base, r.path);
        }
        functions.sort_by_key(|(f, _)| f.counters.start);
        functions
    }
}

#[cfg(not(ephyra_instrumented))]
mod runtime {
    pub fn set_dumped() {}

    use super::Function;

    pub(super) fn counters(_range: Option<std::ops::Range<usize>>) -> Option<Vec<u64>> {
        None
    }

    pub(super) fn functions() -> Vec<(Function, (u64, u64))> {
        Vec::new()
    }

    pub(super) fn profraw() -> Option<Vec<u8>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::names,
        *,
    };

    #[test]
    fn delta_and_within() {
        let before = Snapshot { offset: 0, counters: vec![1, 5, 0, 7] };
        let after = Snapshot { offset: 0, counters: vec![1, 9, 3, 7] };
        let delta = before.delta(&after);
        assert_eq!(delta.hits(), &[(1, 4), (2, 3)]);
        assert!(delta.touches(2) && !delta.touches(3));
        assert_eq!(delta.within(&(2..4)).hits(), &[(2, 3)]);
        assert!(
            Snapshot { offset: 0, counters: vec![] }
                .delta(&Snapshot { offset: 0, counters: vec![] })
                .is_empty()
        );
        let windowed = Snapshot { offset: 10, counters: vec![0, 1] }
            .delta(&Snapshot { offset: 10, counters: vec![0, 2] });
        assert_eq!(windowed.hits(), &[(11, 1)]);
        let mut values = vec![9];
        assert!(!delta.fill(&(3..5), &mut values) && values == [9]);
        assert!(delta.fill(&(0..3), &mut values) && values == [0, 4, 3]);
    }

    #[test]
    fn availability_matches_the_build() {
        assert_eq!(available(), snapshot().is_some());
        if available() {
            let functions = Functions::get();
            assert!(!functions.all().is_empty());
            assert!(
                functions.all().iter().any(|f| f.name.contains("ephyra")),
                "{:?}",
                &functions.all()[..5.min(functions.all().len())]
            );
            // Each name is read from the symbol the profile records.
            for f in functions.all() {
                assert!(!f.symbol.is_empty(), "{f:?}");
                if f.name.contains("ephyra::") {
                    assert!(f.symbol.contains("_R") || f.symbol.contains("_Z"), "{f:?}");
                    assert!(!f.symbol.contains("ephyra::"), "{f:?}");
                }
            }
            // Running code increments its counters.
            let before = snapshot().unwrap();
            let _ = std::hint::black_box(names::md5(b"delta"));
            let after = snapshot().unwrap();
            let delta = before.delta(&after);
            assert!(
                functions.reached(&delta).any(|f| f.name.contains("md5")),
                "{:?}",
                functions.reached(&delta).map(|f| &f.name).collect::<Vec<_>>()
            );
        }
    }
}
