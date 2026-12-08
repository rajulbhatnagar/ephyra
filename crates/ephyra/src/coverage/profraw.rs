// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Reader for the header and the data records of an LLVM raw profile
//! (`.profraw`), as a continuous-mode child writes it: which counters each
//! function owns, and where the counter section lies in the file.
//!
//! The format changes between LLVM majors, so only the versions in
//! [`VERSIONS`] are read and any other is refused, by name. The file is not
//! trusted: every size is checked against the bytes it describes, and every
//! function's counters against the counter section.

use std::ops::Range;

/// The magic of a 64-bit little-endian raw profile: `\xffprofrl` backwards.
const MAGIC: u64 = 0xff6c_7072_6f66_7281;
/// The magic of a 32-bit raw profile (`R` for `r`).
const MAGIC_32: u64 = 0xff6c_7072_6f66_5281;

/// Variant flags in the version word's upper half that change nothing read
/// here: IR-level and context-sensitive instrumentation, entry counts.
const HARMLESS_VARIANTS: u64 = (1 << 56) | (1 << 57) | (1 << 58);
/// Variant flags that change what the counters or the records hold, by name.
const VARIANTS: [(u64, &str); 5] = [
    (1 << 59, "debug-info correlation (names and data are not in the profile)"),
    (1 << 60, "single-byte coverage counters"),
    (1 << 61, "function entry counts only"),
    (1 << 62, "memory profiling"),
    (1 << 63, "temporal profiling"),
];

/// The most functions and counters a profile may claim: 4 Mi functions
/// (288 MiB of records) and 64 Mi counters (512 MiB).
const MAX_RECORDS: u64 = 1 << 22;
const MAX_COUNTERS: u64 = 1 << 26;
/// The most bytes of binary ids, and of padding before the counters.
const MAX_PREFIX: u64 = 1 << 20;

/// How one raw profile version lays out its header and records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// The version number, the version word's lower half.
    pub version: u64,
    /// Which LLVM majors write it, for messages.
    pub llvm: &'static str,
    /// 64-bit words in the header.
    header_words: usize,
    /// The header word holding `CountersDelta`.
    counters_delta_word: usize,
    /// Bytes per data record.
    record_size: usize,
    /// The offset of `NumCounters` in a record.
    num_counters_at: usize,
}

/// The raw profile versions read. Version 10: a 16-word header and 64-byte
/// records (LLVM 19 to 22; 20 and 22 seen). Version 11: 19 words, with
/// `CountersDelta` at word 13, and 72-byte records (LLVM 23).
pub(crate) const VERSIONS: [Layout; 2] = [
    Layout {
        version: 10,
        llvm: "LLVM 19 to 22",
        header_words: 16,
        counters_delta_word: 10,
        record_size: 64,
        num_counters_at: 48,
    },
    Layout {
        version: 11,
        llvm: "LLVM 23",
        header_words: 19,
        counters_delta_word: 13,
        record_size: 72,
        num_counters_at: 56,
    },
];

/// Why a profile was not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unread {
    /// It is shorter than its header says: it may still be being written.
    Incomplete(String),
    /// It is not a profile this reader reads, or is corrupt.
    Refused(String),
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unread::Incomplete(why) | Unread::Refused(why) => f.write_str(why),
        }
    }
}

/// A raw profile's header, checked against the file's length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub layout: Layout,
    /// Data records (functions).
    pub records: u64,
    /// Counters in the counter section.
    pub counters: u64,
    /// `CountersDelta`: the counter section's address minus the data
    /// section's, in the process that wrote the profile.
    counters_delta: u64,
    /// Where the data records start in the file.
    pub data_offset: u64,
    /// Where the counter section starts in the file.
    pub counters_offset: u64,
}

impl Header {
    /// The bytes of the file the header and the data records take: what
    /// [`header`] and [`records`] read.
    pub fn data_end(&self) -> u64 {
        self.data_offset + self.records * self.layout.record_size as u64
    }

    /// The file offset of counter `index`.
    pub fn counter_offset(&self, index: usize) -> u64 {
        self.counters_offset + 8 * index as u64
    }
}

/// The longest header of any version read, in bytes: what to read first.
pub(crate) const MAX_HEADER: usize = 19 * 8;

fn word(bytes: &[u8], k: usize) -> u64 {
    u64::from_le_bytes(bytes[8 * k..8 * k + 8].try_into().expect("8 bytes"))
}

/// Read the header at the start of `bytes`, from a file of `file_len` bytes.
/// [`Unread::Incomplete`] when the file is shorter than the header says, up
/// to the end of its counter section.
pub(crate) fn header(bytes: &[u8], file_len: u64) -> Result<Header, Unread> {
    if bytes.len() < 16 {
        return Err(Unread::Incomplete(format!("the profile has {} bytes", bytes.len())));
    }
    match word(bytes, 0) {
        MAGIC => {},
        m if m == MAGIC.swap_bytes() || m == MAGIC_32.swap_bytes() => {
            return Err(Unread::Refused("the profile is big-endian".to_string()));
        },
        MAGIC_32 => return Err(Unread::Refused("the profile is a 32-bit one".to_string())),
        other => {
            return Err(Unread::Refused(format!(
                "the file is not an LLVM raw profile (magic {other:#018x})"
            )));
        },
    }
    let version_word = word(bytes, 1);
    let number = version_word & 0xffff_ffff;
    let Some(layout) = VERSIONS.iter().find(|l| l.version == number).copied() else {
        let known: Vec<String> =
            VERSIONS.iter().map(|l| format!("{} ({})", l.version, l.llvm)).collect();
        return Err(Unread::Refused(format!(
            "raw profile version {number} is not one ephyra reads: it reads {}",
            known.join(" and ")
        )));
    };
    let flags = version_word & !0xffff_ffff & !HARMLESS_VARIANTS;
    if flags != 0 {
        let named: Vec<&str> =
            VARIANTS.iter().filter(|(bit, _)| flags & bit != 0).map(|(_, name)| *name).collect();
        let named = if named.is_empty() { format!("flags {flags:#x}") } else { named.join(", ") };
        return Err(Unread::Refused(format!(
            "the profile is of a variant ephyra does not read: {named}"
        )));
    }
    let header_bytes = 8 * layout.header_words;
    if bytes.len() < header_bytes {
        return Err(Unread::Incomplete(format!(
            "the profile has {} bytes, fewer than its {header_bytes}-byte header",
            bytes.len()
        )));
    }
    let (binary_ids, records, padding, counters) =
        (word(bytes, 2), word(bytes, 3), word(bytes, 4), word(bytes, 5));
    let counters_delta = word(bytes, layout.counters_delta_word);
    if binary_ids > MAX_PREFIX || padding > MAX_PREFIX {
        return Err(Unread::Refused(format!(
            "the profile's header is corrupt: {binary_ids} bytes of binary ids, {padding} of padding"
        )));
    }
    if records > MAX_RECORDS || counters > MAX_COUNTERS {
        return Err(Unread::Refused(format!(
            "the profile claims {records} functions and {counters} counters, more than ephyra reads"
        )));
    }
    let data_offset = header_bytes as u64 + binary_ids;
    let counters_offset = data_offset + records * layout.record_size as u64 + padding;
    let end = counters_offset + 8 * counters;
    if file_len < end {
        return Err(Unread::Incomplete(format!(
            "the profile has {file_len} bytes, fewer than the {end} its header describes"
        )));
    }
    Ok(Header { layout, records, counters, counters_delta, data_offset, counters_offset })
}

/// One function's record: its identity and its counters, as indices into
/// the counter section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub name_ref: u64,
    pub func_hash: u64,
    pub counters: Range<usize>,
}

/// The records of `data`, the `header.records` data records that follow
/// the header; records without counters are left out. Refused when a record's
/// counters do not lie inside the counter section.
pub(crate) fn records(header: &Header, data: &[u8]) -> Result<Vec<Record>, Unread> {
    let size = header.layout.record_size;
    let want = header.records as usize * size;
    if data.len() < want {
        return Err(Unread::Incomplete(format!(
            "{} bytes of data records, fewer than {want}",
            data.len()
        )));
    }
    let at = header.layout.num_counters_at;
    let section = header.counters as i128 * 8;
    let mut out = Vec::with_capacity(header.records as usize);
    for (i, record) in data[..want].chunks_exact(size).enumerate() {
        let u64_at = |k: usize| u64::from_le_bytes(record[k..k + 8].try_into().expect("8 bytes"));
        let num = u32::from_le_bytes(record[at..at + 4].try_into().expect("4 bytes"));
        if num == 0 {
            continue;
        }
        // `CounterPtr` is relative to the record's own address, which is the
        // data section's plus `i` records; `CountersDelta` places the counter
        // section relative to the data section.
        let pointer = u64_at(16) as i64 as i128;
        let start = pointer + (i * size) as i128 - header.counters_delta as i64 as i128;
        let end = start + 8 * i128::from(num);
        if start < 0 || start % 8 != 0 || end > section {
            return Err(Unread::Refused(format!(
                "record {i}: counters at byte {start} to {end} lie outside the \
                 {section}-byte counter section"
            )));
        }
        let first = (start / 8) as usize;
        out.push(Record {
            name_ref: u64_at(0),
            func_hash: u64_at(8),
            counters: first..first + num as usize,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            Config,
            Source,
            check,
        },
    };

    /// A profile as a continuous-mode child writes it: the header of
    /// `layout`, `ids` bytes of binary ids, one record per `(name_ref,
    /// func_hash, first counter, counters)`, `padding` bytes, then
    /// `counters` counters. The counter section lies `delta` bytes from the
    /// data section, as the process laid them out.
    fn profile(
        layout: &Layout,
        ids: usize,
        records: &[(u64, u64, usize, u32)],
        padding: usize,
        counters: usize,
        delta: i64,
    ) -> Vec<u8> {
        let mut words = vec![0u64; layout.header_words];
        words[0] = MAGIC;
        words[1] = layout.version;
        words[2] = ids as u64;
        words[3] = records.len() as u64;
        words[4] = padding as u64;
        words[5] = counters as u64;
        words[layout.counters_delta_word] = delta as u64;
        let mut out: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        out.resize(out.len() + ids, 0xab);
        for (i, &(name_ref, func_hash, first, num)) in records.iter().enumerate() {
            let mut record = vec![0u8; layout.record_size];
            record[0..8].copy_from_slice(&name_ref.to_le_bytes());
            record[8..16].copy_from_slice(&func_hash.to_le_bytes());
            let pointer = delta + 8 * first as i64 - (i * layout.record_size) as i64;
            record[16..24].copy_from_slice(&pointer.to_le_bytes());
            // A function pointer, which records carry and nothing reads.
            record[32..40].copy_from_slice(&0x5555_0000_1234u64.to_le_bytes());
            let at = layout.num_counters_at;
            record[at..at + 4].copy_from_slice(&num.to_le_bytes());
            out.extend(record);
        }
        out.resize(out.len() + padding, 0);
        out.extend((0..counters as u64).flat_map(|c| c.to_le_bytes()));
        // Names and whatever else follows the counters.
        out.extend_from_slice(b"names\x01follow");
        out
    }

    /// A profile to read: valid in one of the versions read, or of another
    /// version, or corrupted after it was made.
    #[derive(Clone, Debug)]
    struct Case {
        bytes: Vec<u8>,
        /// The version it was made with.
        version: u64,
        /// The records it was made with, when nothing corrupted it.
        intact: Option<Vec<(u64, u64, usize, u32)>>,
    }

    fn case(g: &mut Source) -> Case {
        let layout = *g.pick(&VERSIONS);
        let counters = g.int(0usize..=40);
        let n = g.int(0usize..=6);
        let records: Vec<(u64, u64, usize, u32)> = (0..n)
            .map(|_| {
                let first = g.int(0usize..=counters);
                let num = g.int(0u32..=(counters - first) as u32);
                (g.int(0u64..=u64::MAX), g.int(0u64..=7), first, num)
            })
            .collect();
        let ids = *g.pick(&[0usize, 32, 40]);
        let padding = *g.pick(&[0usize, 8, 4096 - 152]);
        let delta = *g.pick(&[-8 * counters as i64, 4096, 0, -88]);
        let mut bytes = profile(&layout, ids, &records, padding, counters, delta);
        let mut version = layout.version;
        if g.bool_with(0.15) {
            version = *g.pick(&[8, 9, 12, 0, u32::MAX as u64]);
            bytes[8..16].copy_from_slice(&version.to_le_bytes());
        }
        let mut intact = Some(records);
        // Corruption: a word overwritten, the file cut short, a byte flipped.
        match g.int(0u8..=5) {
            0 => {
                let k = g.int(0usize..layout.header_words);
                let value = *g.pick(&[0, 1, u64::MAX, u64::MAX / 2, 1 << 40, 7]);
                bytes[8 * k..8 * k + 8].copy_from_slice(&value.to_le_bytes());
                intact = None;
            },
            1 => {
                let len = g.int(0usize..=bytes.len());
                bytes.truncate(len);
                intact = None;
            },
            2 => {
                let k = g.int(0usize..bytes.len());
                bytes[k] ^= 1 << g.int(0u32..8);
                intact = None;
            },
            3 if !bytes.is_empty() && version == layout.version => {
                // A variant flag.
                bytes[15] |= 1 << g.int(0u32..8);
                intact = None;
            },
            _ => {},
        }
        Case { bytes, version, intact }
    }

    /// Over generated version 10 and 11 profiles, other versions and corrupt
    /// ones: the reader never panics; it refuses every version not in the
    /// table and reads every intact profile of one that is, back to the
    /// records it was made with; and every function's counters it returns
    /// lie inside the counter section, which lies inside the file.
    #[test]
    fn headers_are_read_or_refused() {
        let config = Config::default().seed(11).tests(2000).no_regressions();
        let report = check(&config, case, |case: Case| {
            let file_len = case.bytes.len() as u64;
            let read = header(&case.bytes, file_len).and_then(|h| {
                let data = case.bytes.get(h.data_offset as usize..).unwrap_or_default();
                records(&h, data).map(|r| (h, r))
            });
            // The version the bytes say, whatever corrupted them.
            let actual = case
                .bytes
                .get(8..16)
                .map(|w| u64::from_le_bytes(w.try_into().unwrap()) & 0xffff_ffff);
            let known = actual.is_some_and(|v| VERSIONS.iter().any(|l| l.version == v));
            match &read {
                Ok((h, records)) => {
                    assert!(known, "version {actual:?} was read");
                    assert_eq!(Some(h.layout.version), actual);
                    assert!(h.counter_offset(h.counters as usize) <= file_len);
                    assert!(h.data_end() <= h.counters_offset);
                    for r in records {
                        assert!(!r.counters.is_empty());
                        assert!(r.counters.end as u64 <= h.counters, "{r:?} in {h:?}");
                    }
                },
                // Only a file too short to say its version may be incomplete
                // without one the table knows.
                Err(Unread::Incomplete(why)) => {
                    assert!(known || case.bytes.len() < 16, "version {actual:?}: {why}");
                },
                Err(Unread::Refused(why)) => {
                    let magic = u64::from_le_bytes(case.bytes[..8].try_into().unwrap());
                    if magic == MAGIC && !known {
                        let v = actual.unwrap();
                        assert!(why.contains(&format!("version {v} ")), "{why}");
                    }
                },
            }
            if let Some(made) = &case.intact
                && VERSIONS.iter().any(|l| l.version == case.version)
            {
                let (_, records) = read.as_ref().expect("an intact profile is read");
                let expected: Vec<Record> = made
                    .iter()
                    .filter(|r| r.3 > 0)
                    .map(|&(name_ref, func_hash, first, num)| {
                        Record { name_ref, func_hash, counters: first..first + num as usize }
                    })
                    .collect();
                assert_eq!(records, &expected);
            }
        });
        report.assert_passed();
    }

    /// A version 11 profile, LLVM 23's layout, made here (the live test child
    /// built by rustc 1.100 writes one too): 32 bytes of binary ids, three
    /// functions over 11 counters, the counter section 88 bytes before the data
    /// section. A reader of version 10 only refuses it.
    #[test]
    fn a_version_11_profile_is_read() {
        let layout = VERSIONS[1];
        let bytes = profile(&layout, 32, &[(1, 2, 0, 3), (3, 4, 3, 6), (5, 6, 9, 2)], 0, 11, -88);
        let h = header(&bytes, bytes.len() as u64).expect("version 11 is read");
        assert_eq!((h.layout.version, h.records, h.counters), (11, 3, 11));
        assert_eq!(h.data_offset, 19 * 8 + 32);
        assert_eq!(h.counters_offset, 19 * 8 + 32 + 3 * 72);
        let read = records(&h, &bytes[h.data_offset as usize..]).unwrap();
        let ranges: Vec<Range<usize>> = read.iter().map(|r| r.counters.clone()).collect();
        assert_eq!(ranges, [0..3, 3..9, 9..11]);
    }

    #[test]
    fn other_versions_and_variants_are_refused_by_name() {
        let mut bytes = profile(&VERSIONS[0], 0, &[], 0, 0, 0);
        bytes[8] = 9;
        let why = header(&bytes, bytes.len() as u64).unwrap_err().to_string();
        assert!(why.contains("version 9") && why.contains("10 (LLVM 19 to 22)"), "{why}");
        bytes[8] = 10;
        bytes[15] = 0x10; // single-byte counters
        let why = header(&bytes, bytes.len() as u64).unwrap_err().to_string();
        assert!(why.contains("single-byte"), "{why}");
        bytes[15] = 0x01; // IR-level instrumentation reads the same
        assert!(header(&bytes, bytes.len() as u64).is_ok());
        assert!(matches!(header(&[], 0), Err(Unread::Incomplete(_))));
        let cut = profile(&VERSIONS[1], 0, &[(1, 1, 0, 4)], 0, 4, 0);
        assert!(matches!(header(&cut, cut.len() as u64 - 20), Err(Unread::Incomplete(_))));
    }
}
