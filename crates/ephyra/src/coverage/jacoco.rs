// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! JaCoCo coverage for a JVM worker: the execution data format the JaCoCo agent dumps,
//! and the probe -> line table that turns its probes into the lines of a
//! [`WireCoverage`](super::wire::WireCoverage) model.
//!
//! A JVM worker (`EphyraWorker`, which `ephyra worker-shim java` writes out) runs under
//! the JaCoCo agent with `output=none`, so the agent opens no file and no port, and
//! answers each request with the agent's execution data since the request before
//! (`getExecutionData(true)`), base64 in the reply's `ephyra.jacoco`. `MapGen` builds the
//! probe -> line table once, when the worker starts, with JaCoCo's own Analyzer, one
//! probe at a time; the lines a request ran are the union of its probes' lines.
//!
//! # The execution data format (version `0x1007`, JaCoCo 0.7.5 and later)
//!
//! Big-endian blocks, each a type byte and its fields:
//!
//! - `0x01` header: the magic `0xC0C0` and the version `0x1007`. The first block is a
//!   header; more may follow (dumps appended to one another).
//! - `0x10` session: an id (modified UTF-8 behind a 2-byte length), the start and dump
//!   times (8 bytes each). Skipped.
//! - `0x11` class: the class id (the CRC64 of its class file, 8 bytes), its VM name, and
//!   its probes: a count (a variable-length int, 7 bits a byte, low bits first) and the
//!   probes 8 a byte, the first probe in the lowest bit.
//!
//! A stream that is empty, starts with anything but a header, has another magic or
//! version, a block of another type, a malformed count, or ends inside a block is refused.
//! Nothing is allocated beyond what the stream holds.

use std::collections::{
    BTreeSet,
    HashMap,
};

use serde_json::{
    Value,
    json,
};

use super::wire::WireLimits;

/// The header's magic number.
const MAGIC: u16 = 0xC0C0;
/// The execution data format version JaCoCo writes since 0.7.5.
pub(crate) const FORMAT_VERSION: u16 = 0x1007;
const BLOCK_HEADER: u8 = 0x01;
const BLOCK_SESSION: u8 = 0x10;
const BLOCK_CLASS: u8 = 0x11;

/// The most probes one class may have in the table: JaCoCo numbers them with an int,
/// but a class file holds at most 65 535 methods of at most 64 KiB of code each.
const MAX_PROBES: usize = 1 << 24;
/// The longest name (of a file, a function) the wire format takes; longer ones are
/// left out of the table, with a note.
const MAX_NAME: usize = 1024;
const MAX_PATH: usize = 4096;
/// The most lines a function may span, first to last, in the wire format.
const MAX_SPAN: u32 = 1 << 16;
/// The most stack frames of a failure looked at for its location.
const MAX_FRAMES: usize = 256;

/// One class's probes in an execution data stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecClass {
    /// The class id: the CRC64 of its class file.
    pub(crate) id: u64,
    /// Its VM name (`com/example/Parser$Inner`).
    pub(crate) name: String,
    /// How many probes it has.
    pub(crate) probes: u32,
    /// The probes, 8 a byte, the first in the lowest bit.
    bits: Vec<u8>,
}

impl ExecClass {
    /// A class's probes from booleans.
    #[cfg(test)]
    pub(crate) fn new(id: u64, name: &str, probes: &[bool]) -> Self {
        let mut bits = vec![0u8; probes.len().div_ceil(8)];
        for (i, _) in probes.iter().enumerate().filter(|&(_, &p)| p) {
            bits[i / 8] |= 1 << (i % 8);
        }
        ExecClass { id, name: name.to_string(), probes: probes.len() as u32, bits }
    }

    /// The probes that are set, in order.
    pub(crate) fn hit(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.probes).filter(|&i| self.bits[i as usize / 8] & (1 << (i % 8)) != 0)
    }
}

/// Why an execution data stream was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecError(pub(crate) String);

struct Input<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Input<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], ExecError> {
        let end = self.at.checked_add(n).filter(|&end| end <= self.bytes.len());
        let Some(end) = end else {
            return Err(ExecError(format!(
                "it ends inside {what} (byte {} of {})",
                self.at,
                self.bytes.len()
            )));
        };
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn u8(&mut self, what: &str) -> Result<u8, ExecError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &str) -> Result<u16, ExecError> {
        let b = self.take(2, what)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u64(&mut self, what: &str) -> Result<u64, ExecError> {
        let b = self.take(8, what)?;
        Ok(u64::from_be_bytes(b.try_into().expect("8 bytes")))
    }

    /// `DataInput.readUTF`: a 2-byte length, then modified UTF-8.
    fn utf(&mut self, what: &str) -> Result<String, ExecError> {
        let n = self.u16(what)?;
        let bytes = self.take(usize::from(n), what)?;
        mutf8(bytes).ok_or_else(|| ExecError(format!("{what} is not modified UTF-8")))
    }

    /// JaCoCo's variable-length int: 7 bits a byte, low bits first, the high bit set on
    /// every byte but the last; a Java `int`, so at most 5 bytes and below 2^31.
    fn var_int(&mut self, what: &str) -> Result<u32, ExecError> {
        let mut value: u64 = 0;
        for i in 0..5 {
            let byte = self.u8(what)?;
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return u32::try_from(value)
                    .ok()
                    .filter(|&v| v <= i32::MAX as u32)
                    .ok_or_else(|| ExecError(format!("{what} is {value}, past a Java int")));
            }
        }
        Err(ExecError(format!("{what} runs past 5 bytes")))
    }
}

/// Decode modified UTF-8 (Java's `readUTF`): UTF-8 of UTF-16 units; NUL is written as two
/// bytes, but one is read too, as `readUTF` does; an unpaired surrogate becomes U+FFFD.
fn mutf8(bytes: &[u8]) -> Option<String> {
    let mut units = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let cont = |k: usize| bytes.get(i + k).copied().filter(|c| c & 0xc0 == 0x80);
        let (unit, n) = match b {
            0x00..=0x7f => (u16::from(b), 1),
            0xc0..=0xdf => (u16::from(b & 0x1f) << 6 | u16::from(cont(1)? & 0x3f), 2),
            0xe0..=0xef => {
                let (c1, c2) = (cont(1)?, cont(2)?);
                (u16::from(b & 0x0f) << 12 | u16::from(c1 & 0x3f) << 6 | u16::from(c2 & 0x3f), 3)
            },
            _ => return None,
        };
        units.push(unit);
        i += n;
    }
    Some(String::from_utf16_lossy(&units))
}

/// Parse an execution data stream: its classes, in order (a class may appear more than
/// once, from appended dumps).
pub(crate) fn parse_exec(bytes: &[u8]) -> Result<Vec<ExecClass>, ExecError> {
    let mut input = Input { bytes, at: 0 };
    let mut classes = Vec::new();
    if bytes.is_empty() {
        return Err(ExecError("it is empty, without even a header".to_string()));
    }
    let mut first = true;
    while input.at < bytes.len() {
        let block = input.u8("a block type")?;
        if first && block != BLOCK_HEADER {
            return Err(ExecError(format!("it starts with block {block:#04x}, not a header")));
        }
        first = false;
        match block {
            BLOCK_HEADER => {
                let magic = input.u16("the header")?;
                if magic != MAGIC {
                    return Err(ExecError(format!("its magic number is {magic:#06x}, not 0xc0c0")));
                }
                let version = input.u16("the header")?;
                if version != FORMAT_VERSION {
                    return Err(ExecError(format!(
                        "it is format version {version:#06x}; only {FORMAT_VERSION:#06x} (JaCoCo \
                         0.7.5 and later) is read"
                    )));
                }
            },
            BLOCK_SESSION => {
                input.utf("a session id")?;
                input.u64("a session's start time")?;
                input.u64("a session's dump time")?;
            },
            BLOCK_CLASS => {
                let id = input.u64("a class id")?;
                let name = input.utf("a class name")?;
                let probes = input.var_int("a probe count")?;
                let bits = input.take((probes as usize).div_ceil(8), "a class's probes")?.to_vec();
                classes.push(ExecClass { id, name, probes, bits });
            },
            other => {
                return Err(ExecError(format!(
                    "it has a block of unknown type {other:#04x} at byte {}",
                    input.at - 1
                )));
            },
        }
    }
    Ok(classes)
}

/// Write classes as an execution data stream, as JaCoCo's `ExecutionDataWriter` does.
#[cfg(test)]
pub(crate) fn write_exec(sessions: &[&str], classes: &[ExecClass]) -> Vec<u8> {
    fn utf(out: &mut Vec<u8>, s: &str) {
        let mut bytes = Vec::new();
        for unit in s.encode_utf16() {
            match unit {
                0x01..=0x7f => bytes.push(unit as u8),
                0x00 | 0x80..=0x7ff => {
                    bytes.extend([0xc0 | (unit >> 6) as u8, 0x80 | (unit & 0x3f) as u8]);
                },
                _ => {
                    bytes.extend([
                        0xe0 | (unit >> 12) as u8,
                        0x80 | ((unit >> 6) & 0x3f) as u8,
                        0x80 | (unit & 0x3f) as u8,
                    ]);
                },
            }
        }
        out.extend((bytes.len() as u16).to_be_bytes());
        out.extend(bytes);
    }
    let mut out = vec![BLOCK_HEADER];
    out.extend(MAGIC.to_be_bytes());
    out.extend(FORMAT_VERSION.to_be_bytes());
    for session in sessions {
        out.push(BLOCK_SESSION);
        utf(&mut out, session);
        out.extend(1u64.to_be_bytes());
        out.extend(2u64.to_be_bytes());
    }
    for class in classes {
        out.push(BLOCK_CLASS);
        out.extend(class.id.to_be_bytes());
        utf(&mut out, &class.name);
        let mut n = class.probes;
        while n >= 0x80 {
            out.push(0x80 | (n & 0x7f) as u8);
            n >>= 7;
        }
        out.push(n as u8);
        out.extend(&class.bits);
    }
    out
}

/// Decode standard base64 with padding (`java.util.Base64.getEncoder()`).
pub(crate) fn base64(text: &str) -> Result<Vec<u8>, String> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return Err(format!("its base64 is {} characters, not a multiple of 4", text.len()));
    }
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let quads = text.len() / 4;
    for (q, quad) in text.as_chunks::<4>().0.iter().enumerate() {
        let pad =
            if q + 1 == quads { quad.iter().rev().take_while(|&&c| c == b'=').count() } else { 0 };
        if pad > 2 {
            return Err("its base64 has more than two `=`".to_string());
        }
        let mut word = 0u32;
        for &c in &quad[..4 - pad] {
            word = word << 6 | value(c).ok_or("its base64 has a character outside the alphabet")?;
        }
        word <<= 6 * pad as u32;
        let bytes = word.to_be_bytes();
        out.extend(&bytes[1..4 - pad]);
    }
    Ok(out)
}

/// A class of the table: its name, and each probe's counters in the worker's numbering.
#[derive(Debug)]
struct Class {
    name: String,
    probes: u32,
    /// The counters of probe `p` are `counters[offsets[p]..offsets[p + 1]]`.
    offsets: Vec<u32>,
    counters: Vec<u32>,
    /// Its source file, as the model names it, if it has one in the table.
    file: Option<String>,
}

/// The probe -> line table of a JVM worker: what `MapGen` found, as a wire table to
/// announce to each worker process, and how to turn the agent's probes into its counters.
#[derive(Debug)]
pub(crate) struct ProbeTable {
    /// The JaCoCo version the table was built with.
    version: String,
    classes: HashMap<u64, Class>,
    /// Class ids by VM name, for failure locations.
    by_name: HashMap<String, u64>,
    /// The `ephyra` key that announces the table: source, files and functions.
    announce: Value,
    /// What was left out of the table, for every run's health.
    notes: Vec<String>,
}

/// What one reply's coverage came to.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Translated {
    /// The `ephyra` key to feed the wire source: hits, and where the request failed.
    pub(crate) ephyra: Value,
    /// Why the request's coverage is missing, if it is.
    pub(crate) missing: Option<String>,
    /// Classes that ran but are not in the table, as (id, VM name), for the run's health
    /// ([`unknown_note`]).
    pub(crate) unknown: Vec<(u64, String)>,
}

/// The health note for a class that ran but is not in the table.
pub(crate) fn unknown_note(id: u64, name: &str) -> String {
    format!(
        "class {} (id {id:016x}) ran under the agent, but the probe table does not have it: \
         its class file is not on the classpath MapGen read, or differs from the one there; \
         its coverage is not tracked",
        super::wire::clean(name, 256)
    )
}

fn field<'a>(class: &'a Value, key: &str) -> Result<&'a Value, String> {
    class.get(key).ok_or_else(|| format!("a class without `{key}`"))
}

impl ProbeTable {
    /// The table from `MapGen`'s output. `file` turns a class's source file, relative to
    /// its package root (`com/example/Parser.java`), into the name the model gives it.
    /// Refused when it is not what `MapGen` writes, or does not fit the wire format's
    /// default limits.
    pub(crate) fn from_mapgen(
        output: &Value,
        file: impl Fn(&str) -> String,
    ) -> Result<ProbeTable, String> {
        let version =
            output.get("jacoco").and_then(Value::as_str).ok_or("no `jacoco` version")?.to_string();
        let list = output.get("classes").and_then(Value::as_array).ok_or("no `classes` array")?;
        let limits = WireLimits::default();
        let mut table = ProbeTable {
            version,
            classes: HashMap::new(),
            by_name: HashMap::new(),
            announce: Value::Null,
            notes: Vec::new(),
        };
        let (mut files, mut file_ids) = (Vec::<String>::new(), HashMap::<String, usize>::new());
        let mut functions = Vec::new();
        let mut next_counter: usize = 0;
        let (mut no_lines, mut too_long) = (0usize, Vec::new());
        for class in list {
            let id = field(class, "id")?
                .as_str()
                .filter(|s| (1..=16).contains(&s.len()))
                .and_then(|s| u64::from_str_radix(s, 16).ok())
                .ok_or("a class id that is not 1 to 16 hex digits")?;
            let name = field(class, "name")?.as_str().ok_or("a class name that is not a string")?;
            // As messages show it: MapGen's names are not trusted either.
            let shown = super::wire::clean(name, 256);
            let probes = field(class, "probes")?
                .as_u64()
                .and_then(|p| usize::try_from(p).ok())
                .filter(|&p| p <= MAX_PROBES)
                .ok_or_else(|| format!("class {shown}: a probe count past {MAX_PROBES}"))?;
            let methods =
                field(class, "methods")?.as_array().ok_or("a class's methods are not an array")?;
            let map = field(class, "map")?.as_array().ok_or("a class's map is not an array")?;
            if map.len() != probes {
                return Err(format!(
                    "class {shown}: {} probes mapped, {probes} counted",
                    map.len()
                ));
            }
            if let Some(known) = table.classes.get(&id) {
                // The same class file twice on the classpath: the same table.
                if known.name == name && known.probes as usize == probes {
                    continue;
                }
                return Err(format!(
                    "classes {} and {shown} have the same class id {id:016x}",
                    super::wire::clean(&known.name, 256)
                ));
            }
            let source = match field(class, "file")? {
                Value::Null => None,
                Value::String(rel) => Some(file(rel)),
                _ => return Err(format!("class {shown}: a file that is not a string")),
            };
            let long_path = source.as_ref().is_some_and(|f| f.len() > MAX_PATH);
            if long_path {
                // Its methods are left out with it, as one entry.
                too_long.push(name.to_string());
            }
            let source = source.filter(|f| f.len() <= MAX_PATH);
            // Each method's lines, with the worker's counter of each, when it is in the
            // table.
            let mut method_lines: Vec<Option<HashMap<u32, u32>>> =
                Vec::with_capacity(methods.len());
            let mut uses = HashMap::<&str, usize>::new();
            for m in methods.iter().filter_map(|m| m.get(0).and_then(Value::as_str)) {
                *uses.entry(m).or_default() += 1;
            }
            let overloaded = |m: &str| uses.get(m).copied().unwrap_or(0) > 1;
            for method in methods {
                let (m_name, desc, lines) = method
                    .as_array()
                    .filter(|m| m.len() == 3)
                    .and_then(|m| Some((m[0].as_str()?, m[1].as_str()?, m[2].as_array()?)))
                    .ok_or_else(|| {
                        format!("class {shown}: a method that is not [name, desc, lines]")
                    })?;
                let lines: Vec<u32> = lines
                    .iter()
                    .map(|l| l.as_u64().and_then(|l| u32::try_from(l).ok()).filter(|&l| l > 0))
                    .collect::<Option<_>>()
                    .ok_or_else(|| format!("class {shown}: a line that is not 1 to 2^32 - 1"))?;
                let mut distinct = lines.clone();
                distinct.sort_unstable();
                distinct.dedup();
                let function = format!(
                    "{}::{m_name}{}",
                    name.replace('/', "::"),
                    if overloaded(m_name) {
                        desc.split(')').next().unwrap_or("").to_string() + ")"
                    } else {
                        String::new()
                    }
                );
                let (Some(source), Some(&first), Some(&last)) =
                    (&source, distinct.first(), distinct.last())
                else {
                    no_lines += usize::from(!long_path);
                    method_lines.push(None);
                    continue;
                };
                if distinct.len() != lines.len()
                    || last - first >= MAX_SPAN
                    || function.len() > MAX_NAME
                {
                    too_long.push(function);
                    method_lines.push(None);
                    continue;
                }
                if next_counter + lines.len() > limits.counters {
                    return Err(format!(
                        "more than {} lines in the classes covered; narrow the includes",
                        limits.counters
                    ));
                }
                if !file_ids.contains_key(source) && files.len() >= limits.files {
                    return Err(format!(
                        "more than {} source files in the classes covered; narrow the includes",
                        limits.files
                    ));
                }
                let next_file = files.len();
                let file_id = *file_ids.entry(source.clone()).or_insert(next_file);
                if file_id == files.len() {
                    files.push(source.clone());
                }
                let at: HashMap<u32, u32> = lines
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| (l, (next_counter + i) as u32))
                    .collect();
                next_counter += lines.len();
                functions.push(json!([file_id, function, lines]));
                method_lines.push(Some(at));
            }
            let (mut offsets, mut counters) = (Vec::with_capacity(probes + 1), Vec::new());
            offsets.push(0u32);
            for (p, pairs) in map.iter().enumerate() {
                let pairs = pairs.as_array().filter(|a| a.len() % 2 == 0).ok_or_else(|| {
                    format!("class {shown}: probe {p}'s map is not [method, line, ...]")
                })?;
                let mut set = BTreeSet::new();
                for pair in pairs.as_chunks::<2>().0 {
                    let (m, line) = (pair[0].as_u64(), pair[1].as_u64());
                    let method =
                        m.and_then(|m| method_lines.get(usize::try_from(m).ok()?)).ok_or_else(
                            || format!("class {shown}: probe {p} names a method it lacks"),
                        )?;
                    let Some(method) = method else {
                        continue;
                    };
                    let counter =
                        line.and_then(|l| method.get(&u32::try_from(l).ok()?)).ok_or_else(
                            || format!("class {shown}: probe {p} names a line its method lacks"),
                        )?;
                    set.insert(*counter);
                }
                counters.extend(set);
                offsets.push(
                    u32::try_from(counters.len())
                        .map_err(|_| format!("class {shown}: too large"))?,
                );
            }
            // Of two classes of one name, the first MapGen wrote (the JVM loads the first on
            // the classpath; a name with a copy MapGen skipped is located nowhere, below).
            table.by_name.entry(name.to_string()).or_insert(id);
            table.classes.insert(
                id,
                Class {
                    name: name.to_string(),
                    probes: probes as u32,
                    offsets,
                    counters,
                    file: source,
                },
            );
        }
        let skipped = output.get("skipped").and_then(Value::as_array);
        for entry in skipped.into_iter().flatten() {
            // Which copy the JVM loads is unknown, so a frame there is located nowhere.
            if let Some(name) =
                entry.get(0).and_then(Value::as_str).and_then(|e| e.strip_suffix(".class"))
            {
                table.by_name.remove(name);
            }
        }
        if let Some(skipped) = skipped
            && let Some(first) = skipped.first()
        {
            let first = first.get(0).and_then(Value::as_str).unwrap_or("?");
            table.notes.push(format!(
                "{} class file{} or classpath entr{} matching the includes could not be read by \
                 MapGen (the first: {}), and {} not tracked",
                skipped.len(),
                if skipped.len() == 1 { "" } else { "s" },
                if skipped.len() == 1 { "y" } else { "ies" },
                super::wire::clean(first, 256),
                if skipped.len() == 1 { "is" } else { "are" }
            ));
        }
        if no_lines > 0 {
            table.notes.push(format!(
                "{no_lines} method{} of the covered classes have no line numbers or no source \
                 file (compiled without -g?) and are not tracked",
                if no_lines == 1 { "" } else { "s" }
            ));
        }
        if let Some(first) = too_long.first() {
            table.notes.push(format!(
                "{} methods or source files are left out of the coverage table: a name past \
                 {MAX_NAME} bytes (a path past {MAX_PATH}), or lines that span more than \
                 {MAX_SPAN} (the first: {})",
                too_long.len(),
                super::wire::clean(first, 256)
            ));
        }
        table.announce = json!({"cov": {
            "source": {"name": "jacoco (probes)", "counts": false, "novelty": false},
            "files": files,
            "t": functions,
        }});
        Ok(table)
    }

    /// The `ephyra` key that announces the table to a fresh worker process's numbering.
    pub(crate) fn announce(&self) -> &Value {
        &self.announce
    }

    /// Notes on what the table left out, for every run.
    pub(crate) fn notes(&self) -> &[String] {
        &self.notes
    }

    /// One reply's `ephyra` key (`v`, the agent's version; `jacoco`, its execution data
    /// in base64; `trace`, the stack of a failure as `[class, line]` frames, innermost
    /// first) in the wire format.
    pub(crate) fn translate(&self, ephyra: Option<&Value>) -> Translated {
        let mut out = Translated::default();
        let mut wire = serde_json::Map::new();
        if let Some(at) = ephyra.and_then(|e| e.get("trace")).and_then(|t| self.location(t)) {
            wire.insert("at".to_string(), at);
        }
        match self.hits(ephyra, &mut out.unknown) {
            Ok(hits) => {
                let h: Vec<Value> = hits.into_iter().map(|c| json!([c, 1])).collect();
                wire.insert("cov".to_string(), json!({ "h": h }));
            },
            Err(why) => out.missing = Some(why),
        }
        out.ephyra = Value::Object(wire);
        out
    }

    fn hits(
        &self,
        ephyra: Option<&Value>,
        unknown: &mut Vec<(u64, String)>,
    ) -> Result<BTreeSet<u32>, String> {
        let ephyra =
            ephyra.ok_or("the reply has no `ephyra` key with the agent's execution data")?;
        let version = ephyra.get("v").and_then(Value::as_str).unwrap_or("unknown");
        if version != self.version {
            return Err(format!(
                "the agent is JaCoCo {}, but the probe table was built with JaCoCo {}: they \
                 must be the same",
                super::wire::clean(version, 64),
                self.version
            ));
        }
        let exec = ephyra
            .get("jacoco")
            .and_then(Value::as_str)
            .ok_or("the reply has no `ephyra.jacoco` execution data")?;
        let exec = base64(exec).map_err(|e| format!("its execution data: {e}"))?;
        let classes = parse_exec(&exec).map_err(|e| format!("its execution data: {}", e.0))?;
        // Appended dumps may name a class more than once: its probes are OR-ed first, so
        // the work is the stream's size, not its size times the lines of a probe.
        let mut merged: HashMap<u64, ExecClass> = HashMap::new();
        let mut order = Vec::new();
        for class in classes {
            match merged.get_mut(&class.id) {
                Some(seen) if seen.name == class.name && seen.probes == class.probes => {
                    for (a, b) in seen.bits.iter_mut().zip(&class.bits) {
                        *a |= b;
                    }
                },
                Some(seen) => {
                    return Err(format!(
                        "class id {:016x} is both {} and {} in the run",
                        class.id,
                        super::wire::clean(&seen.name, 256),
                        super::wire::clean(&class.name, 256)
                    ));
                },
                None => {
                    order.push(class.id);
                    merged.insert(class.id, class);
                },
            }
        }
        let mut hits = BTreeSet::new();
        for id in order {
            let class = &merged[&id];
            let Some(known) = self.classes.get(&class.id) else {
                unknown.push((class.id, class.name.clone()));
                continue;
            };
            if known.name != class.name {
                return Err(format!(
                    "class id {:016x} is {} in the probe table but {} in the run",
                    class.id,
                    super::wire::clean(&known.name, 256),
                    super::wire::clean(&class.name, 256)
                ));
            }
            if known.probes != class.probes {
                return Err(format!(
                    "class {} has {} probes in the run but {} in the probe table",
                    super::wire::clean(&known.name, 256),
                    class.probes,
                    known.probes
                ));
            }
            for probe in class.hit() {
                let p = probe as usize;
                let range = known.offsets[p] as usize..known.offsets[p + 1] as usize;
                hits.extend(&known.counters[range]);
            }
        }
        Ok(hits)
    }

    /// The innermost frame of `trace` in a class of the table, as a wire `at`.
    fn location(&self, trace: &Value) -> Option<Value> {
        trace.as_array()?.iter().take(MAX_FRAMES).find_map(|frame| {
            let class = frame.get(0)?.as_str()?.replace('.', "/");
            let line = frame.get(1)?.as_u64().filter(|&l| l > 0 && l <= u64::from(u32::MAX))?;
            let file = self.classes.get(self.by_name.get(&class)?)?.file.as_ref()?;
            Some(json!({"file": file, "line": line}))
        })
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            Config,
            gens::{
                self,
                Gen,
            },
        },
    };

    /// A class: any id, any name (NUL and astral characters too, which modified UTF-8
    /// writes its own way), any probes.
    fn class_gen() -> impl Gen<Value = (u64, String, Vec<bool>)> {
        (gens::int(0u64..=u64::MAX), gens::string(), gens::vec(gens::bool()).len(0..=300))
    }

    fn classes(spec: &[(u64, String, Vec<bool>)]) -> Vec<ExecClass> {
        spec.iter().map(|(id, name, probes)| ExecClass::new(*id, name, probes)).collect()
    }

    /// Execution data round-trips: every class, with its id, name and exactly its set
    /// probes, comes back from what JaCoCo's writer would write. A prefix of the stream
    /// parses exactly when it ends between two blocks, to the classes before that point;
    /// every other prefix is refused.
    #[test]
    fn exec_streams_round_trip_and_truncation_is_refused() {
        let config = Config::default().seed(11).tests(300).no_regressions().name("exec_round_trip");
        crate::check(
            &config,
            (gens::vec(class_gen()).len(0..=5), gens::int(0usize..=2)),
            |(spec, sessions)| {
                let written = classes(&spec);
                let ids: Vec<&str> =
                    ["ip-1", "s\u{e9}ssion\u{0}"].into_iter().take(sessions).collect();
                let bytes = write_exec(&ids, &written);
                let read = parse_exec(&bytes).expect("a written stream parses");
                assert_eq!(read, written);
                for ((_, _, probes), got) in spec.iter().zip(&read) {
                    let set: Vec<u32> =
                        (0..probes.len() as u32).filter(|&i| probes[i as usize]).collect();
                    assert_eq!(got.hit().collect::<Vec<_>>(), set);
                }
                // Where blocks end, and how many classes come before each such point.
                let mut ends: Vec<(usize, usize)> =
                    (0..=ids.len()).map(|s| (write_exec(&ids[..s], &[]).len(), 0)).collect();
                ends.extend(
                    (1..=written.len()).map(|c| (write_exec(&ids, &written[..c]).len(), c)),
                );
                for cut in 0..bytes.len() {
                    match (parse_exec(&bytes[..cut]), ends.iter().find(|e| e.0 == cut)) {
                        (Ok(got), Some(&(_, n))) => assert_eq!(got, written[..n]),
                        (Err(_), None) => {},
                        (got, end) => {
                            panic!("prefix {cut} of {}: {got:?}, a block end: {end:?}", bytes.len())
                        },
                    }
                }
            },
        )
        .assert_passed();
    }

    /// Any bytes at all: the parser never panics and allocates no more than the input
    /// holds; a stream that does not start with a whole, right header is refused.
    #[test]
    fn exec_parsing_never_panics_and_checks_its_header() {
        let config = Config::default().seed(12).tests(2000).no_regressions().name("exec_any_bytes");
        let valid = write_exec(&["s"], &[ExecClass::new(7, "A", &[true, false, true])]);
        crate::check(
            &config,
            (
                gens::vec(gens::int(0u8..=255)).len(0..=64),
                gens::int(0usize..=valid.len()),
                gens::int(0usize..=valid.len()),
                gens::int(0u8..=255),
            ),
            move |(noise, at, flip, value)| {
                // Noise alone, and a valid stream with one byte changed, then cut and
                // continued with noise.
                let _ = parse_exec(&noise);
                let mut bytes = valid.clone();
                if let Some(b) = bytes.get_mut(flip) {
                    *b = value;
                }
                bytes.truncate(at);
                bytes.extend(&noise);
                let parsed = parse_exec(&bytes);
                let header_ok = bytes.len() >= 5
                    && bytes[0] == BLOCK_HEADER
                    && bytes[1..3] == MAGIC.to_be_bytes()
                    && bytes[3..5] == FORMAT_VERSION.to_be_bytes();
                if !header_ok {
                    assert!(parsed.is_err(), "{bytes:?}");
                }
                if let Ok(classes) = parsed {
                    let held: usize = classes.iter().map(|c| c.bits.len() + c.name.len()).sum();
                    assert!(held <= bytes.len(), "{held} from {}", bytes.len());
                }
            },
        )
        .assert_passed();
    }

    #[test]
    fn exec_edges() {
        let ok = write_exec(&[], &[]);
        assert_eq!(parse_exec(&ok), Ok(vec![]));
        assert!(parse_exec(&[]).unwrap_err().0.contains("empty"));
        let mut v = ok.clone();
        v[4] = 0x06;
        assert!(parse_exec(&v).unwrap_err().0.contains("version 0x1006"), "an older format");
        assert!(parse_exec(&[0x11, 0, 0]).unwrap_err().0.contains("not a header"));
        let mut unknown = ok.clone();
        unknown.push(0x12);
        assert!(parse_exec(&unknown).unwrap_err().0.contains("unknown type 0x12"));
        // A probe count of 2^31 - 1 with nothing behind it allocates nothing.
        let mut huge = ok.clone();
        huge.extend([BLOCK_CLASS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x07]);
        assert!(parse_exec(&huge).unwrap_err().0.contains("ends inside a class's probes"));
        let mut past = ok.clone();
        past.extend([BLOCK_CLASS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x08]);
        assert!(parse_exec(&past).unwrap_err().0.contains("past a Java int"));
        let mut long = ok.clone();
        long.extend([BLOCK_CLASS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0x80, 0x80, 0x80, 0x80, 0x80, 0]);
        assert!(parse_exec(&long).unwrap_err().0.contains("past 5 bytes"));
        // A NUL written as one byte reads, as `readUTF` reads it.
        let mut nul = ok.clone();
        nul.extend([BLOCK_CLASS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 3, b'a', 0, b'b', 0]);
        assert_eq!(parse_exec(&nul).unwrap()[0].name, "a\u{0}b");
        // Appended dumps: a second header is fine.
        let mut twice = write_exec(&["a"], &[ExecClass::new(1, "A", &[true])]);
        twice.extend(write_exec(&["b"], &[ExecClass::new(1, "A", &[false])]));
        assert_eq!(parse_exec(&twice).unwrap().len(), 2);
        // What EphyraWorker sent for `Target.classify("12")` under JaCoCo 0.8.12.
        let real = base64(
            "AcDAEAcQADFpcC0xMC0wLTMtMTg3LnVzLWVhc3QtMi5jb21wdXRlLmludGVybmFsLTQ2NjM2ODNiAAAB\
             olShgswAAAGiVKGC1hFkSwPt8gfPqAAHSGFybmVzcwMEETw9dksUI1a8AAZUYXJnZXQVGAAA",
        )
        .unwrap();
        let read = parse_exec(&real).unwrap();
        assert_eq!(read[1].id, 0x3c3d_764b_1423_56bc);
        assert_eq!((read[1].name.as_str(), read[1].probes), ("Target", 21));
        assert_eq!(read[1].hit().collect::<Vec<_>>(), [3, 4], "the spike's set for `12`");
    }

    #[test]
    fn base64_is_strict() {
        assert_eq!(base64("").unwrap(), b"");
        assert_eq!(base64("TWFu").unwrap(), b"Man");
        assert_eq!(base64("TWE=").unwrap(), b"Ma");
        assert_eq!(base64("TQ==").unwrap(), b"M");
        assert_eq!(base64("+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        for bad in ["TQ=", "T===", "TQ==TQ==", "TW\nu", "TW-u", "TQ=a"] {
            assert!(base64(bad).is_err(), "{bad}");
        }
    }

    /// What MapGen wrote for the spike's `Target` and `Harness` under JaCoCo 0.8.12.
    fn spike_table() -> Value {
        serde_json::from_str(
            r#"{"jacoco":"0.8.12.202403310830","classes":[
            {"id":"644b03edf207cfa8","name":"Harness","file":"Harness.java","probes":3,
             "methods":[["<init>","()V",[1]],["handle","(Ljava/lang/String;)Ljava/lang/String;",[1]]],
             "map":[[0,1],[1,1],[1,1]]},
            {"id":"3c3d764b142356bc","name":"Target","file":"Target.java","probes":21,
             "methods":[["<init>","()V",[2]],["classify","(Ljava/lang/String;)Ljava/lang/String;",[4,5,6,7,8,10,11,12,13,15]]],
             "map":[[0,2],[1,4],[1,4,1,5],[1,4,1,5],[1,5],[1,4,1,5,1,6],[1,4,1,5,1,6],[1,6],[1,4,1,5,1,6,1,7],[1,8],[1,8],
                    [1,4,1,5,1,6,1,7,1,10,1,11],[1,12],[1,12],[1,12],[1,12],[1,12],[1,12,1,13],
                    [1,4,1,5,1,6,1,7,1,10,1,11,1,15],[1,4,1,5,1,6,1,7,1,10,1,11,1,15],[1,15]]}]}"#,
        )
        .unwrap()
    }

    fn reply(table: &ProbeTable, classes: &[ExecClass]) -> Translated {
        let exec = write_exec(&["s"], classes);
        let b64 = encode64(&exec);
        table.translate(Some(&json!({"v": "0.8.12.202403310830", "jacoco": b64})))
    }

    fn encode64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let w = u32::from(chunk[0]) << 16
                | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for i in 0..4 {
                out.push(
                    if i <= chunk.len() {
                        A[(w >> (18 - 6 * i) & 63) as usize] as char
                    } else {
                        '='
                    },
                );
            }
        }
        out
    }

    #[test]
    fn base64_round_trips() {
        let config = Config::default().seed(13).tests(300).no_regressions().name("base64");
        crate::check(&config, gens::vec(gens::int(0u8..=255)).len(0..=40), |bytes: Vec<u8>| {
            assert_eq!(base64(&encode64(&bytes)).unwrap(), bytes);
        })
        .assert_passed();
    }

    #[test]
    fn probes_become_the_lines_of_their_union() {
        let table = ProbeTable::from_mapgen(&spike_table(), |rel| format!("src/{rel}")).unwrap();
        let t = &table.announce()["cov"]["t"];
        assert_eq!(t[3], json!([1, "Target::classify", [4, 5, 6, 7, 8, 10, 11, 12, 13, 15]]));
        assert_eq!(
            table.announce()["cov"]["files"],
            json!(["src/Harness.java", "src/Target.java"])
        );
        // `classify("12")`: probes 3 and 4, lines 4 and 5 (counters 3 and 4).
        let mut probes = vec![false; 21];
        probes[3] = true;
        probes[4] = true;
        let out = reply(&table, &[ExecClass::new(0x3c3d_764b_1423_56bc, "Target", &probes)]);
        assert_eq!(out.missing, None);
        assert_eq!(out.ephyra, json!({"cov": {"h": [[3, 1], [4, 1]]}}));
        // A class the table lacks is noted, not fatal; a wrong name or probe count is.
        let out = reply(&table, &[ExecClass::new(5, "Other", &[true])]);
        assert_eq!((out.missing, out.unknown), (None, vec![(5, "Other".to_string())]));
        let out = reply(&table, &[ExecClass::new(0x3c3d_764b_1423_56bc, "Tarjet", &probes)]);
        assert!(out.missing.unwrap().contains("Target in the probe table but Tarjet"));
        let out = reply(&table, &[ExecClass::new(0x3c3d_764b_1423_56bc, "Target", &[true])]);
        assert!(out.missing.unwrap().contains("1 probes in the run but 21"));
        // Another JaCoCo, or no execution data, loses the request's coverage.
        let other = table.translate(Some(&json!({"v": "0.8.13", "jacoco": ""})));
        assert!(other.missing.unwrap().contains("must be the same"));
        assert!(table.translate(None).missing.is_some());
        let bad = table.translate(Some(&json!({"v": "0.8.12.202403310830", "jacoco": "AQ=="})));
        assert!(bad.missing.unwrap().contains("ends inside the header"));
        // The innermost frame in a class of the table is where the request failed.
        let trace = json!({"trace": [["jdk.internal.X", 3], ["Target", -1], ["Target", 12], ["Harness", 1]]});
        let out = table.translate(Some(&trace));
        assert_eq!(out.ephyra["at"], json!({"file": "src/Target.java", "line": 12}));
        // A class with a copy MapGen could not read: which one ran is unknown, so the next
        // frame is where.
        let mut skipped = spike_table();
        skipped["skipped"] = json!([["Target.class", "java.io.IOException"]]);
        let table = ProbeTable::from_mapgen(&skipped, |rel| format!("src/{rel}")).unwrap();
        assert_eq!(
            table.translate(Some(&trace)).ephyra["at"],
            json!({"file": "src/Harness.java", "line": 1})
        );
    }

    /// A fresh worker process is announced the table again, and its numbering is the
    /// same: what a request hits after a restart is the same counters of the model.
    #[test]
    fn a_restarted_worker_keeps_its_counters() {
        use crate::coverage::{
            source::{
                CaseCoverage,
                CoverageSource,
            },
            wire::WireCoverage,
        };
        let mut skipped = spike_table();
        skipped["skipped"] = json!([["demo/Bad.class", "java.lang.IllegalArgumentException"]]);
        let table = ProbeTable::from_mapgen(&skipped, str::to_string).unwrap();
        let wire = WireCoverage::new();
        wire.set_standing_notes(table.notes().to_vec());
        let mut probes = vec![false; 21];
        probes[3] = true;
        let target = ExecClass::new(0x3c3d_764b_1423_56bc, "Target", &probes);
        let mut seen = Vec::new();
        for _ in 0..2 {
            wire.process_started();
            wire.announce(table.announce());
            wire.start_run();
            wire.begin_case();
            wire.reply(Some(&reply(&table, std::slice::from_ref(&target)).ephyra));
            match wire.end_case() {
                CaseCoverage::Hits(delta) => seen.push(delta.hits().to_vec()),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(seen[0], [(3, 1), (4, 1)]);
        assert_eq!(seen[0], seen[1]);
        assert_eq!(wire.model().functions().len(), 4, "announced twice, interned once");
        assert_eq!(wire.info().name, "jacoco (probes)");
        let health = wire.health();
        assert!(health.iter().any(|h| h.contains("demo/Bad.class")), "{health:?}");
    }

    /// A class named twice in one dump is OR-ed; named twice differently, the request's
    /// coverage is missing; many classes outside the table make a few notes.
    #[test]
    fn repeated_and_unknown_classes() {
        let table = ProbeTable::from_mapgen(&spike_table(), str::to_string).unwrap();
        let id = 0x3c3d_764b_1423_56bc;
        let (mut a, mut b) = (vec![false; 21], vec![false; 21]);
        a[1] = true;
        b[20] = true;
        let out =
            reply(&table, &[ExecClass::new(id, "Target", &a), ExecClass::new(id, "Target", &b)]);
        assert_eq!(out.ephyra, json!({"cov": {"h": [[3, 1], [12, 1]]}}));
        let out =
            reply(&table, &[ExecClass::new(id, "Target", &a), ExecClass::new(id, "Other", &b)]);
        assert!(out.missing.unwrap().contains("both Target and Other"));
        let many: Vec<ExecClass> = (0..100).map(|i| ExecClass::new(i, "X", &[true])).collect();
        let out = reply(&table, &many);
        assert_eq!((out.missing, out.unknown.len()), (None, 100));
    }

    #[test]
    fn a_table_that_is_not_mapgen_s_is_refused() {
        let base = spike_table();
        let mut cases: Vec<(Value, &str)> = Vec::new();
        let mut set = |path: &[&str], value: Value, why: &'static str| {
            let mut v = base.clone();
            let mut at = &mut v;
            for key in path {
                at = match key.parse::<usize>() {
                    Ok(i) => &mut at[i],
                    Err(_) => &mut at[*key],
                };
            }
            *at = value;
            cases.push((v, why));
        };
        set(&["classes", "1", "probes"], json!(20), "20 counted");
        set(&["classes", "1", "id"], json!("644b03edf207cfa8"), "same class id");
        set(&["classes", "1", "id"], json!("not hex"), "hex digits");
        set(&["classes", "1", "map", "0"], json!([0, 3]), "a line its method lacks");
        set(&["classes", "1", "map", "0"], json!([7, 2]), "a method it lacks");
        set(&["classes", "1", "map", "0"], json!([0]), "is not [method, line");
        set(&["classes", "1", "methods", "0", "2"], json!([0]), "1 to 2^32");
        set(&["classes", "1", "probes"], json!(1u64 << 40), "a probe count past");
        set(&["jacoco"], Value::Null, "version");
        for (v, why) in cases {
            let err = ProbeTable::from_mapgen(&v, str::to_string).unwrap_err();
            assert!(err.contains(why), "{why}: {err}");
        }
        let mut bidi = base.clone();
        bidi["classes"][1]["name"] = json!("T\u{202e}x");
        bidi["classes"][1]["probes"] = json!(20);
        let err = ProbeTable::from_mapgen(&bidi, str::to_string).unwrap_err();
        assert!(err.contains("T\\u{202e}x"), "{err}");
        let long = ProbeTable::from_mapgen(&base, |rel| format!("{}/{rel}", "d".repeat(MAX_PATH)))
            .unwrap();
        assert_eq!(long.notes().len(), 1, "{:?}", long.notes());
        assert!(long.notes()[0].contains("2 methods or source files"), "{:?}", long.notes());
        // The same class file twice is one class; a method without lines is noted.
        let mut twice = base.clone();
        let dup = twice["classes"][1].clone();
        twice["classes"].as_array_mut().unwrap().push(dup);
        twice["classes"][0]["methods"][0][2] = json!([]);
        let table = ProbeTable::from_mapgen(&twice, str::to_string).unwrap();
        assert_eq!(table.classes.len(), 2);
        assert!(table.notes()[0].contains("1 method of"), "{:?}", table.notes());
        // Overloads keep apart by their parameters.
        let mut over = base.clone();
        over["classes"][1]["methods"][0] = json!(["classify", "(I)V", [2]]);
        let table = ProbeTable::from_mapgen(&over, str::to_string).unwrap();
        assert_eq!(table.announce()["cov"]["t"][2][1], json!("Target::classify(I)"));
    }
}
