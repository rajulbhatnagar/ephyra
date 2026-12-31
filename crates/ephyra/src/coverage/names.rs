// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The profile names section: mangled function names keyed by the MD5-based
//! `NameRef` the data records carry.

use std::{
    collections::{
        BTreeMap,
        HashMap,
        HashSet,
    },
    fmt,
};

use super::mapping::uleb;

/// The most bytes of names [`parse`] inflates, over all chunks: the names
/// section of a binary or a profile need not be trusted.
pub(crate) const MAX_NAMES: usize = 1 << 30;

/// Parse the `__llvm_prf_names` blob: a sequence of chunks, each
/// `uleb128 uncompressed_size, uleb128 compressed_size, bytes`, where a
/// compressed size of zero means the bytes are plain and otherwise they are
/// zlib-compressed. Names within a chunk are separated by `\x01`. A chunk
/// inflates to at most the size it declares, and all of them to at most
/// [`MAX_NAMES`] bytes, counting what chunks that failed to inflate were let
/// inflate; one that would inflate further gives no names.
pub(crate) fn parse(blob: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut pos = 0;
    let mut budget = MAX_NAMES;
    while pos < blob.len() {
        let Ok((uncompressed, next)) = uleb(blob, pos) else { break };
        let Ok((compressed, next)) = uleb(blob, next) else { break };
        let declared = usize::try_from(uncompressed).unwrap_or(usize::MAX);
        let (chunk, after) = if compressed == 0 {
            let end = next.saturating_add(declared).min(blob.len());
            (blob[next..end].to_vec(), end)
        } else {
            let packed = usize::try_from(compressed).unwrap_or(usize::MAX);
            let end = next.saturating_add(packed).min(blob.len());
            let limit = declared.min(budget);
            // A chunk that fails to inflate is charged what it was let inflate.
            let inflated =
                miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&blob[next..end], limit)
                    .unwrap_or_else(|_| {
                        budget = budget.saturating_sub(limit);
                        Vec::new()
                    });
            (inflated, end)
        };
        budget = budget.saturating_sub(chunk.len());
        for name in chunk.split(|b| *b == 1).filter(|n| !n.is_empty()) {
            names.push(String::from_utf8_lossy(name).into_owned());
        }
        pos = after;
        if budget == 0 {
            break;
        }
    }
    names
}

/// Map `NameRef` (the low 64 bits of the MD5 of the name) to the name.
pub(crate) fn by_ref(names: Vec<String>) -> HashMap<u64, String> {
    names.into_iter().map(|n| (name_ref(n.as_bytes()), n)).collect()
}

/// LLVM's `IndexedInstrProf::ComputeHash`: the first eight bytes of the MD5
/// digest as a little-endian integer. Keys function names and filename
/// tables alike.
pub(crate) fn name_ref(bytes: &[u8]) -> u64 {
    let digest = md5(bytes);
    u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"))
}

/// The mangled symbol of a PGO function name. Local functions carry a
/// `<file>:` prefix before it.
fn symbol(name: &str) -> &str {
    match name.find(":_") {
        Some(i) if name[i + 1..].starts_with("_R") || name[i + 1..].starts_with("_ZN") => {
            &name[i + 1..]
        },
        _ => name,
    }
}

/// A demangled, prefix-stripped version of a PGO function name.
pub(crate) fn pretty(name: &str) -> String {
    format!("{:#}", rustc_demangle::demangle(symbol(name)))
}

/// What the function is an instantiation of, the same text for all of its
/// instantiations: the path of its definition, starting with the name of the
/// crate. It has no generic arguments and no types; a module numbers its
/// impls, so that tells them apart. Two builds of one crate in a binary, such
/// as the library with and without its tests, give the same text. `None`
/// unless the name has v0 mangling, which instrumented Rust code has.
///
/// The names can be a worker binary's, so they are untrusted: a symbol longer
/// than [`MAX_V0_SYMBOL`], nested deeper than [`MAX_V0_DEPTH`], or whose back
/// references would have it read more than [`V0_FUEL`] bytes reads as `None`.
pub(crate) fn definition(name: &str) -> Option<String> {
    let symbol = symbol(name).strip_prefix("_R").filter(|symbol| symbol.is_ascii())?;
    if symbol.len() > MAX_V0_SYMBOL {
        return None;
    }
    let mut path = String::new();
    let fuel = std::cell::Cell::new(V0_FUEL);
    V0 { symbol, at: 0, depth: 0, fuel: &fuel }.path(Some(&mut path))?;
    Some(path)
}

/// The longest v0 symbol whose definition is read, in bytes.
pub(crate) const MAX_V0_SYMBOL: usize = 1 << 20;
/// The deepest nesting of v0 productions read, as rustc-demangle allows.
pub(crate) const MAX_V0_DEPTH: usize = 500;
/// The bytes a v0 symbol's reading may consume in all, back references
/// included, so that following them stays linear in it.
pub(crate) const V0_FUEL: usize = 4 * MAX_V0_SYMBOL;

/// A reader of the v0 mangling (RFC 2603). Each method reads past one
/// production of its grammar, within the depth and the fuel left.
struct V0<'a> {
    symbol: &'a str,
    at: usize,
    depth: usize,
    fuel: &'a std::cell::Cell<usize>,
}

impl<'a> V0<'a> {
    /// Consume `bytes` of fuel; `None` once it runs out.
    fn burn(&self, bytes: usize) -> Option<()> {
        let left = self.fuel.get().checked_sub(bytes)?;
        self.fuel.set(left);
        Some(())
    }

    /// Read one production one level deeper.
    fn deeper(&mut self, read: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        if self.depth >= MAX_V0_DEPTH {
            return None;
        }
        self.burn(1)?;
        self.depth += 1;
        let read = read(self);
        self.depth -= 1;
        read
    }

    fn next(&mut self) -> Option<u8> {
        let byte = *self.symbol.as_bytes().get(self.at)?;
        self.burn(1)?;
        self.at += 1;
        Some(byte)
    }

    fn eat(&mut self, tag: u8) -> bool {
        let eaten = self.symbol.as_bytes().get(self.at) == Some(&tag);
        self.at += usize::from(eaten);
        eaten
    }

    /// The text up to a `_`.
    fn number(&mut self) -> Option<&'a str> {
        let rest = self.symbol.get(self.at..)?;
        let end = rest.find('_')?;
        self.burn(end + 1)?;
        self.at += end + 1;
        Some(&rest[..end])
    }

    /// `tag` and the number after it, or nothing.
    fn tagged(&mut self, tag: u8) -> Option<&'a str> {
        let start = self.at;
        if self.eat(tag) {
            self.number()?;
        }
        Some(&self.symbol[start..self.at])
    }

    /// Items up to an `E`.
    fn list(&mut self, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        while !self.eat(b'E') {
            item(self)?;
        }
        Some(())
    }

    /// The identifier and its disambiguator, as `name#disambiguator`.
    fn identifier(&mut self, out: Option<&mut String>) -> Option<()> {
        let disambiguator = self.tagged(b's')?;
        let punycode = self.eat(b'u');
        let start = self.at;
        if !self.eat(b'0') {
            while self.symbol.as_bytes().get(self.at).is_some_and(u8::is_ascii_digit) {
                self.at += 1;
            }
        }
        let len: usize = self.symbol[start..self.at].parse().ok()?;
        self.burn(len.saturating_add(self.at - start))?;
        if len > 0 {
            self.eat(b'_');
        }
        let name = self.symbol.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        if let Some(out) = out {
            if punycode {
                // Decode the identifier as a single-component v0 path.
                out.push_str(&pretty(&format!("_RCu{}", &self.symbol[start..self.at])));
            } else {
                out.push_str(name);
            }
            out.extend(["#", disambiguator]);
        }
        Some(())
    }

    /// The definition that the path leads to goes to `out`, if there is one.
    fn path(&mut self, out: Option<&mut String>) -> Option<()> {
        self.deeper(|this| this.path_here(out))
    }

    fn path_here(&mut self, mut out: Option<&mut String>) -> Option<()> {
        let start = self.at;
        match self.next()? {
            b'C' => {
                let mut root = String::new();
                self.identifier(Some(&mut root))?;
                if let Some(out) = out {
                    // The disambiguator tells builds of the crate apart.
                    out.push_str(root.split('#').next()?);
                }
                Some(())
            },
            b'N' => {
                let namespace = self.next()?;
                self.path(out.as_deref_mut())?;
                if let Some(out) = out.as_deref_mut() {
                    out.push_str("::");
                    out.push(namespace.into());
                }
                self.identifier(out)
            },
            b'I' => {
                self.path(out)?;
                self.list(Self::generic_argument)
            },
            b'M' => {
                self.impl_path(out)?;
                self.ty()
            },
            b'X' => {
                self.impl_path(out)?;
                self.ty()?;
                self.path(None)
            },
            // A method that the trait provides.
            b'Y' => {
                self.ty()?;
                self.path(out)
            },
            b'B' => {
                let target = self.number()?;
                match out {
                    // Only what comes before can be referred to.
                    Some(_) => {
                        let symbol = &self.symbol[..start];
                        let at = base_62(target)?;
                        V0 { symbol, at, depth: self.depth, fuel: self.fuel }.path(out)
                    },
                    None => Some(()),
                }
            },
            _ => None,
        }
    }

    /// The module of an impl and the number of the impl in it. The compiler
    /// writes an uninstantiated generic impl of a trait as a path of namespace
    /// `I` with the parameters as arguments, and any other impl like this.
    fn impl_path(&mut self, mut out: Option<&mut String>) -> Option<()> {
        if self.symbol.as_bytes().get(self.at) == Some(&b'I') {
            return self.path(out);
        }
        let number = self.tagged(b's')?;
        self.path(out.as_deref_mut())?;
        if let Some(out) = out {
            out.extend(["::I#", number]);
        }
        Some(())
    }

    fn generic_argument(&mut self) -> Option<()> {
        if self.eat(b'K') {
            self.constant()
        } else if self.tagged(b'L')?.is_empty() {
            self.ty()
        } else {
            Some(())
        }
    }

    fn ty(&mut self) -> Option<()> {
        self.deeper(Self::ty_here)
    }

    fn ty_here(&mut self) -> Option<()> {
        let start = self.at;
        match self.next()? {
            b'a'..=b'z' => Some(()),
            b'A' => {
                self.ty()?;
                self.constant()
            },
            b'S' | b'P' | b'O' => self.ty(),
            b'R' | b'Q' => {
                self.tagged(b'L')?;
                self.ty()
            },
            b'T' => self.list(Self::ty),
            b'F' => {
                self.tagged(b'G')?;
                self.eat(b'U');
                if self.eat(b'K') && !self.eat(b'C') {
                    self.identifier(None)?;
                }
                self.list(Self::ty)?;
                self.ty()
            },
            b'D' => {
                self.tagged(b'G')?;
                self.list(|this| {
                    this.path(None)?;
                    while this.eat(b'p') {
                        this.identifier(None)?;
                        this.ty()?;
                    }
                    Some(())
                })?;
                self.tagged(b'L')?;
                Some(())
            },
            _ => {
                self.at = start;
                self.path(None)
            },
        }
    }

    fn constant(&mut self) -> Option<()> {
        self.deeper(Self::constant_here)
    }

    fn constant_here(&mut self) -> Option<()> {
        match self.next()? {
            b'p' => Some(()),
            b'R' | b'Q' => self.constant(),
            b'A' | b'T' => self.list(Self::constant),
            b'V' => {
                self.path(None)?;
                match self.next()? {
                    b'U' => Some(()),
                    b'T' => self.list(Self::constant),
                    b'S' => {
                        self.list(|this| {
                            this.identifier(None)?;
                            this.constant()
                        })
                    },
                    _ => None,
                }
            },
            // A type and its value, or a back reference.
            _ => self.number().map(|_| ()),
        }
    }
}

/// The value of a base 62 number, which is without digits for zero.
fn base_62(digits: &str) -> Option<usize> {
    if digits.is_empty() {
        return Some(0);
    }
    let value = digits.bytes().try_fold(0usize, |value, digit| {
        let digit = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'z' => digit - b'a' + 10,
            b'A'..=b'Z' => digit - b'A' + 36,
            _ => return None,
        };
        value.checked_mul(62)?.checked_add(digit.into())
    })?;
    value.checked_add(1)
}

/// The longest demangled C++ name kept, in bytes; a symbol whose
/// demangling would be longer is left mangled. Itanium substitutions let a
/// few hundred bytes of symbol demangle to hundreds of megabytes, so the
/// text is cut off as it is written.
pub(crate) const MAX_DEMANGLED: usize = 64 * 1024;

/// The longest C++ symbol demangled, in bytes; a longer one is left
/// mangled, which bounds the time one name can take.
pub(crate) const MAX_SYMBOL: usize = 16 * 1024;

/// The stack the names are demangled on. `cpp_demangle` bounds its
/// recursion (96 levels parsing, 128 printing), but a level can take tens of
/// kilobytes in a debug build, more than a test thread's 2 MiB holds.
const DEMANGLE_STACK: usize = 32 * 1024 * 1024;

/// How a function's profile name reads in reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Readable {
    /// As shown: `base`, with a suffix when it is a C++ function's and
    /// another function's `base` is the same (see [`readable_all`]).
    pub name: String,
    /// The demangled name: a Rust symbol's path, as `rustc_demangle`'s
    /// alternate form prints it (the hash and any `<file>:` prefix
    /// dropped); a C++ symbol's name with its parameters, without its
    /// return type, after its `<file>: ` prefix when it has one; anything
    /// else as it is.
    pub base: String,
    /// The qualified name filters match and modules group by: `base`
    /// without the file prefix, parameters and qualifiers.
    pub path: String,
}

/// The readable names of the functions `records` lists as `(name_ref,
/// func_hash, profile name)`, in order. A function's identity is its
/// `(name_ref, func_hash)`; the same identity gets the same name, and a
/// C++ (Itanium) function a name no other identity has: where it would
/// read like another function, a constructor or destructor gets its
/// variant (`… [D0]`, `… [C2]`) when that tells it apart, and any other
/// `#<n>`, numbered in `(name_ref, func_hash)` order. Rust and C names
/// read as their demangler or the profile gives them, even when two
/// functions share one (copies of a function in several codegen units,
/// instances of a generic under legacy mangling).
///
/// The demangling runs on a thread of its own with a large stack; if that
/// thread cannot be started, C++ names stay mangled.
pub(crate) fn readable_all(records: &[(u64, u64, &str)]) -> Vec<Readable> {
    let on_big_stack = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("ephyra-demangle".to_string())
            .stack_size(DEMANGLE_STACK)
            .spawn_scoped(scope, || disambiguate(records, true))
            .map(|handle| handle.join())
    });
    match on_big_stack {
        Ok(Ok(read)) => read,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => disambiguate(records, false),
    }
}

fn disambiguate(records: &[(u64, u64, &str)], cpp: bool) -> Vec<Readable> {
    // Each identity once, in (name_ref, func_hash) order, with its records.
    let mut identities: BTreeMap<(u64, u64), Vec<usize>> = BTreeMap::new();
    for (i, (name_ref, func_hash, _)) in records.iter().enumerate() {
        identities.entry((*name_ref, *func_hash)).or_default().push(i);
    }
    let first: Vec<usize> = identities.values().map(|records| records[0]).collect();
    let mut read: Vec<Readable> = first.iter().map(|&i| readable(records[i].2, cpp)).collect();
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (k, r) in read.iter().enumerate() {
        groups.entry(r.base.clone()).or_default().push(k);
    }
    let mut taken: HashSet<String> = groups.keys().cloned().collect();
    // The next number to try per stem, so numbering stays linear.
    let mut next: HashMap<String, usize> = HashMap::new();
    for (base, members) in groups.iter().filter(|(_, members)| members.len() > 1) {
        // Only C++ functions are told apart; Rust and C read as before.
        let members: Vec<usize> =
            members.iter().copied().filter(|&k| is_itanium(records[first[k]].2)).collect();
        if members.is_empty() {
            continue;
        }
        let symbols: Vec<&str> = members.iter().map(|&k| records[first[k]].2).collect();
        let variants: Vec<Option<&str>> = (0..members.len())
            .map(|m| {
                if members.len() > MAX_VARIANT_GROUP {
                    return None;
                }
                (0..members.len()).filter(|&o| o != m).find_map(|o| variant(symbols[m], symbols[o]))
            })
            .collect();
        let labelled: Vec<Option<String>> =
            variants.iter().map(|v| v.map(|v| format!("{base} [{v}]"))).collect();
        for (m, &k) in members.iter().enumerate() {
            let unique = labelled[m].as_ref().filter(|name| {
                labelled.iter().filter(|other| other.as_ref() == Some(name)).count() == 1
                    && !taken.contains(*name)
            });
            let name = match unique {
                Some(name) => name.clone(),
                None => {
                    let stem = labelled[m].as_deref().unwrap_or(base);
                    let n = next.entry(stem.to_string()).or_insert(1);
                    loop {
                        let candidate = format!("{stem}#{n}");
                        *n += 1;
                        if !taken.contains(&candidate) {
                            break candidate;
                        }
                    }
                },
            };
            taken.insert(name.clone());
            read[k].name = name;
        }
    }
    let mut out = vec![None; records.len()];
    for (r, indices) in read.into_iter().zip(identities.into_values()) {
        for i in indices {
            out[i] = Some(r.clone());
        }
    }
    out.into_iter().map(|r| r.expect("every record has an identity")).collect()
}

/// Colliding groups larger than this are numbered without looking for
/// constructor and destructor variants, which compares every pair.
const MAX_VARIANT_GROUP: usize = 16;

/// How a Rust profile name reads, as [`readable_all`] reads it: no other
/// function's name changes how a Rust name reads.
pub(crate) fn readable_rust(profile_name: &str) -> Readable {
    readable(profile_name, false)
}

/// How one profile name reads, before disambiguation. Local functions
/// carry a `<file>:` prefix before the mangled symbol. `rustc_demangle`
/// reads it first; when it does not accept it and it is an Itanium symbol
/// (`_Z…`), `cpp_demangle` does; otherwise the name stays as it is.
fn readable(profile_name: &str, cpp: bool) -> Readable {
    let (file, symbol) = split_file(profile_name);
    if let Ok(rust) = rustc_demangle::try_demangle(symbol) {
        let shown = format!("{rust:#}");
        return Readable { name: shown.clone(), base: shown.clone(), path: shown };
    }
    if cpp
        && symbol.starts_with("_Z")
        && let Some((shown, path)) = itanium(symbol)
    {
        let shown = match file {
            Some(file) => format!("{file}: {shown}"),
            None => shown,
        };
        return Readable { name: shown.clone(), base: shown, path };
    }
    let name = profile_name.to_string();
    Readable { name: name.clone(), base: name.clone(), path: name }
}

/// A profile name's `<file>:` prefix, when it has one before a mangled
/// symbol, and the symbol.
fn split_file(name: &str) -> (Option<&str>, &str) {
    match name.find(":_") {
        Some(i) if name[i + 1..].starts_with("_R") || name[i + 1..].starts_with("_Z") => {
            (Some(&name[..i]), &name[i + 1..])
        },
        _ => (None, name),
    }
}

/// Whether `profile_name` is read as an Itanium C++ symbol.
fn is_itanium(profile_name: &str) -> bool {
    let (_, symbol) = split_file(profile_name);
    symbol.starts_with("_Z") && rustc_demangle::try_demangle(symbol).is_err()
}

/// The C++ reading of an Itanium symbol, `(with parameters, path)`, both
/// without the return type; `None` when `cpp_demangle` rejects it, panics
/// on it, or either text would be longer than [`MAX_DEMANGLED`].
/// `cpp_demangle` bounds its own recursion (parsing and printing), deep
/// enough to need [`DEMANGLE_STACK`] in a debug build.
fn itanium(symbol: &str) -> Option<(String, String)> {
    use cpp_demangle::{
        DemangleOptions,
        Symbol,
    };
    if symbol.len() > MAX_SYMBOL {
        return None;
    }
    std::panic::catch_unwind(|| {
        let parsed = Symbol::new(symbol.as_bytes()).ok()?;
        let text = |options: DemangleOptions| {
            let mut out = Capped(String::new());
            parsed.structured_demangle(&mut out, &options).ok()?;
            Some(out.0).filter(|text| !text.is_empty())
        };
        let shown = text(DemangleOptions::new().no_return_type())?;
        let path = text(DemangleOptions::new().no_return_type().no_params())?;
        Some((shown, path))
    })
    .ok()
    .flatten()
}

/// Text that refuses to grow past [`MAX_DEMANGLED`] bytes.
struct Capped(String);

impl fmt::Write for Capped {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.0.len() + s.len() > MAX_DEMANGLED {
            return Err(fmt::Error);
        }
        self.0.push_str(s);
        Ok(())
    }
}

/// The constructor or destructor variant (`C1`, `D0`, …) that tells
/// `symbol` apart from `other`, when the two differ in one byte only: a
/// digit after `C` or `D`, as in `_ZN3FooD0Ev` and `_ZN3FooD1Ev`.
fn variant<'a>(symbol: &'a str, other: &str) -> Option<&'a str> {
    let (a, b) = (symbol.as_bytes(), other.as_bytes());
    if a.len() != b.len() {
        return None;
    }
    let mut differ = (0..a.len()).filter(|&i| a[i] != b[i]);
    let i = differ.next()?;
    if i == 0 || differ.next().is_some() {
        return None;
    }
    (matches!(a[i - 1], b'C' | b'D') && a[i].is_ascii_digit() && b[i].is_ascii_digit())
        .then(|| &symbol[i - 1..=i])
}

/// RFC 1321 MD5, needed only to recover names from their hashes.
pub(crate) fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> =
        (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) =
        (0x6745_2301u32, 0xefcd_ab89u32, 0x98ba_dcfeu32, 0x1032_5476u32);
    let mut message = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in message.chunks(64) {
        let m: Vec<u32> =
            chunk.chunks(4).map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes"))).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::OnceLock,
    };

    use {
        super::*,
        crate::{
            Config,
            Source,
            check,
        },
    };

    /// What a generated profile name must read as.
    #[derive(Clone, Debug)]
    enum Expect {
        /// An Itanium C++ symbol from the grammar: its qualified name, how it
        /// is shown (file prefix, parameters, ` const`), and its
        /// constructor or destructor variant.
        Cpp { path: String, shown: String, variant: Option<&'static str> },
        /// A legacy Rust symbol: shown as its path, the file prefix dropped.
        Rust { path: String },
        /// A C name, shown as it is.
        Plain,
        /// Anything else (corrupt, pathological, real): demangled, or back
        /// unchanged when no demangler accepts it.
        Either,
    }

    #[derive(Clone, Debug)]
    struct Sym {
        name: String,
        func_hash: u64,
        expect: Expect,
    }

    const IDS: [&str; 9] = ["ada", "url", "helpers", "trim", "Foo", "get_href", "x", "parse", "a1"];
    const FILES: [&str; 3] = ["ada.cpp", "src/x.cc", "lib/a b.cpp"];
    const PARAMS: [(&str, &str); 10] = [
        ("i", "int"),
        ("c", "char"),
        ("b", "bool"),
        ("l", "long"),
        ("d", "double"),
        ("f", "float"),
        ("j", "unsigned int"),
        ("Pc", "char*"),
        ("PKc", "char const*"),
        ("Ri", "int&"),
    ];

    fn ident(g: &mut Source) -> String {
        if g.bool_with(0.8) {
            return (*g.pick(&IDS)).to_string();
        }
        let len = g.int(1usize..=12);
        let first = *g.pick(b"aqzK_".as_slice()) as char;
        let rest: String = (1..len).map(|_| *g.pick(b"abcxyz019_".as_slice()) as char).collect();
        format!("{first}{rest}").replace("__", "_")
    }

    fn source_name(id: &str) -> String {
        format!("{}{id}", id.len())
    }

    fn params(g: &mut Source) -> (String, String) {
        let n = g.int(0usize..=3);
        if n == 0 {
            return ("v".to_string(), "()".to_string());
        }
        let picked: Vec<_> = (0..n).map(|_| *g.pick(&PARAMS)).collect();
        let mangled = picked.iter().map(|p| p.0).collect::<String>();
        let shown = picked.iter().map(|p| p.1).collect::<Vec<_>>().join(", ");
        (mangled, format!("({shown})"))
    }

    /// A symbol from a small Itanium grammar: free and nested functions,
    /// const members, internal linkage (`L`), constructors and destructors.
    /// Returns the mangled name, the path, the shown name and the variant.
    fn itanium(g: &mut Source) -> (String, String, String, Option<&'static str>) {
        let scopes: Vec<String> = (0..g.int(0usize..=3)).map(|_| ident(g)).collect();
        let prefix: String = scopes.iter().map(|s| source_name(s)).collect();
        let qualified = |last: &str| {
            scopes.iter().map(String::as_str).chain([last]).collect::<Vec<_>>().join("::")
        };
        match g.int(0u8..=3) {
            0 => {
                let f = ident(g);
                let local = if g.bool() { "L" } else { "" };
                let (pm, ps) = params(g);
                (format!("_Z{local}{}{pm}", source_name(&f)), f.clone(), format!("{f}{ps}"), None)
            },
            1 => {
                let f = ident(g);
                let scopes_prefix =
                    if scopes.is_empty() { source_name("ns") } else { prefix.clone() };
                let path = if scopes.is_empty() { format!("ns::{f}") } else { qualified(&f) };
                let konst = !scopes.is_empty() && g.bool();
                let local = if g.bool() { "L" } else { "" };
                let (pm, ps) = params(g);
                (
                    format!(
                        "_ZN{}{scopes_prefix}{local}{}E{pm}",
                        if konst { "K" } else { "" },
                        source_name(&f)
                    ),
                    path.clone(),
                    format!("{path}{ps}{}", if konst { " const" } else { "" }),
                    None,
                )
            },
            2 => {
                let class = ident(g);
                let variant = *g.pick(&["C1", "C2", "C3"]);
                let (pm, ps) = params(g);
                let path = format!("{}::{class}", qualified(&class));
                (
                    format!("_ZN{prefix}{}{variant}E{pm}", source_name(&class)),
                    path.clone(),
                    format!("{path}{ps}"),
                    Some(variant),
                )
            },
            _ => {
                let class = ident(g);
                let variant = *g.pick(&["D0", "D1", "D2"]);
                let path = format!("{}::~{class}", qualified(&class));
                (
                    format!("_ZN{prefix}{}{variant}Ev", source_name(&class)),
                    path.clone(),
                    format!("{path}()"),
                    Some(variant),
                )
            },
        }
    }

    /// A type that doubles in its demangled length at every level, by
    /// substitution: `A<A<int, int>, A<int, int>>` and so on.
    fn doubling(levels: usize) -> String {
        let sub = |i: usize| -> String {
            const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
            if i == 0 {
                return "S_".to_string();
            }
            let (mut n, mut digits) = (i - 1, Vec::new());
            loop {
                digits.push(DIGITS[n % 36]);
                n /= 36;
                if n == 0 {
                    break;
                }
            }
            digits.reverse();
            format!("S{}_", String::from_utf8(digits).expect("ascii"))
        };
        let mut s = String::from("_Z1f1AIiiE");
        for k in 1..levels {
            s.push_str(&format!("S_I{}{}E", sub(k), sub(k)));
        }
        s
    }

    /// The defined `_Z` symbols of the host's libstdc++, the corpus the
    /// spike demangled (`nm -D --defined-only`); empty when there is none.
    fn libstdcxx() -> &'static [String] {
        static CORPUS: OnceLock<Vec<String>> = OnceLock::new();
        CORPUS.get_or_init(|| {
            use object::{
                Object,
                ObjectSymbol,
            };
            let paths = [
                "/usr/lib64/libstdc++.so.6",
                "/usr/lib/x86_64-linux-gnu/libstdc++.so.6",
                "/usr/lib/aarch64-linux-gnu/libstdc++.so.6",
                "/lib/x86_64-linux-gnu/libstdc++.so.6",
            ];
            let Some(data) = paths.iter().find_map(|p| std::fs::read(p).ok()) else {
                return Vec::new();
            };
            let Ok(file) = object::File::parse(&*data) else { return Vec::new() };
            let mut names: Vec<String> = file
                .dynamic_symbols()
                .filter(|s| s.is_definition() || !s.is_undefined())
                .filter_map(|s| s.name().ok().map(str::to_string))
                .filter(|n| n.starts_with("_Z"))
                .collect();
            names.sort();
            names.dedup();
            names
        })
    }

    fn with_file(g: &mut Source, symbol: &str) -> (String, Option<&'static str>) {
        if g.bool_with(0.3) {
            let file = *g.pick(&FILES);
            (format!("{file}:{symbol}"), Some(file))
        } else {
            (symbol.to_string(), None)
        }
    }

    /// Profile names: grammar C++ symbols (with constructor and destructor
    /// siblings, file prefixes and duplicates under another hash), legacy
    /// Rust symbols, C names, corrupt and pathological symbols, and real
    /// libstdc++ symbols.
    fn symbols(g: &mut Source) -> Vec<Sym> {
        let mut out: Vec<Sym> = Vec::new();
        let count = g.int(1usize..=24);
        for _ in 0..count {
            let hash = g.int(0u64..=3);
            match g.int(0u8..=9) {
                0..=4 => {
                    let (mangled, path, shown, variant) = itanium(g);
                    let (name, file) = with_file(g, &mangled);
                    let shown_as =
                        |s: &str| file.map_or_else(|| s.to_string(), |f| format!("{f}: {s}"));
                    out.push(Sym {
                        name: name.clone(),
                        func_hash: hash,
                        expect: Expect::Cpp {
                            path: path.clone(),
                            shown: shown_as(&shown),
                            variant,
                        },
                    });
                    // The other variants of a constructor or destructor print
                    // the same; so does the same symbol under another hash.
                    if let Some(v) = variant
                        && g.bool()
                    {
                        let others: &[&'static str] = if v.starts_with('C') {
                            &["C1", "C2", "C3"]
                        } else {
                            &["D0", "D1", "D2"]
                        };
                        for &other in others.iter().filter(|o| **o != v) {
                            if g.bool() {
                                let at = name.rfind(v).expect("the variant is in the symbol");
                                let sibling = format!("{}{other}{}", &name[..at], &name[at + 2..]);
                                out.push(Sym {
                                    name: sibling,
                                    func_hash: hash,
                                    expect: Expect::Cpp {
                                        path: path.clone(),
                                        shown: shown_as(&shown),
                                        variant: Some(other),
                                    },
                                });
                            }
                        }
                    }
                    if g.bool_with(0.15) {
                        out.push(Sym {
                            name,
                            func_hash: hash + 10,
                            expect: Expect::Cpp { path, shown: shown_as(&shown), variant },
                        });
                    }
                },
                5 => {
                    let parts: Vec<String> = (0..g.int(1usize..=3)).map(|_| ident(g)).collect();
                    let hex: String =
                        (0..16).map(|_| *g.pick(b"0123456789abcdef".as_slice()) as char).collect();
                    let mangled = format!(
                        "_ZN{}17h{hex}E",
                        parts.iter().map(|p| source_name(p)).collect::<String>()
                    );
                    let (name, _) = with_file(g, &mangled);
                    // A copy under another hash reads the same, as before.
                    let copies = if g.bool_with(0.2) { 2 } else { 1 };
                    for copy in 0..copies {
                        out.push(Sym {
                            name: name.clone(),
                            func_hash: hash + 10 * copy,
                            expect: Expect::Rust { path: parts.join("::") },
                        });
                    }
                },
                6 => {
                    let plain = ident(g).replace('_', "c");
                    let (name, _) = with_file(g, &plain);
                    out.push(Sym { name, func_hash: hash, expect: Expect::Plain });
                },
                7 => {
                    // Corrupt: truncated, a byte replaced, or junk appended.
                    let (mut mangled, ..) = itanium(g);
                    match g.int(0u8..=2) {
                        0 => mangled.truncate(g.int(2..=mangled.len())),
                        1 => {
                            let at = g.int(2..mangled.len());
                            let byte = *g.pick(b"0123456789_EINSZLKv$.<( ".as_slice()) as char;
                            mangled.replace_range(at..=at, &byte.to_string());
                        },
                        _ => mangled.push_str(g.pick(&["E", "_", "3abc", " ", "IiE", "S_"])),
                    }
                    let (name, _) = with_file(g, &mangled);
                    out.push(Sym { name, func_hash: hash, expect: Expect::Either });
                },
                8 => {
                    // Pathological: output that doubles per level, or a huge name.
                    let mangled = match g.int(0u8..=4) {
                        0 => doubling(g.int(1usize..=48)),
                        // Valid nesting, as deep as the recursion limits
                        // allow and past them.
                        3 => format!("_Z1fILi1EEvDT{}fp_E", "ng".repeat(g.int(1usize..=120))),
                        4 => format!("_Z1f{}i", "P".repeat(g.int(1usize..=200))),
                        1 => {
                            let len = *g.pick(&[200usize, 5_000, 70_000]);
                            format!("_Z{len}{}v", "a".repeat(len))
                        },
                        _ => {
                            let depth = g.int(1usize..=400);
                            format!("_Z1f{}iE", "1AI".repeat(depth))
                        },
                    };
                    out.push(Sym { name: mangled, func_hash: hash, expect: Expect::Either });
                },
                _ => {
                    let corpus = libstdcxx();
                    // One draw either way, so the rest of the case does not
                    // depend on whether the host has a corpus.
                    let at = g.int(0usize..=u32::MAX as usize);
                    if !corpus.is_empty() {
                        let name = corpus[at % corpus.len()].clone();
                        out.push(Sym { name, func_hash: hash, expect: Expect::Either });
                    }
                },
            }
        }
        out
    }

    /// `name` without its disambiguation suffix: the stem, the variant
    /// (` [D1]`) and the number (`#2`).
    fn split_suffix(name: &str) -> (&str, Option<&str>, Option<&str>) {
        let (rest, number) = match name.rfind('#') {
            Some(i) if i + 1 < name.len() && name[i + 1..].bytes().all(|b| b.is_ascii_digit()) => {
                (&name[..i], Some(&name[i + 1..]))
            },
            _ => (name, None),
        };
        let b = rest.as_bytes();
        let n = b.len();
        if n >= 5
            && &rest[n - 5..n - 3] == " ["
            && matches!(b[n - 3], b'C' | b'D')
            && b[n - 2].is_ascii_digit()
            && b[n - 1] == b']'
        {
            (&rest[..n - 5], Some(&rest[n - 3..n - 1]), number)
        } else {
            (rest, None, number)
        }
    }

    /// Every profile name reads as what it is, a C++ one apart from every
    /// other: building the names never panics or overflows the stack, even
    /// from a test thread; a C++ symbol reads demangled, with its file
    /// prefix kept and its qualified name as its path; a Rust or C name
    /// reads as before; a symbol no demangler accepts comes back unchanged;
    /// no name grows without bound; a function (`name_ref`, `func_hash`)
    /// has one name, and a C++ function a name no other function has, a
    /// suffix (`[D1]`, `#2`) added only where names would collide.
    #[test]
    fn profile_names_read_demangled_and_distinct() {
        let config = Config::default().seed(7).tests(300).no_regressions();
        let report = check(&config, symbols, |syms: Vec<Sym>| {
            let records: Vec<(u64, u64, &str)> = syms
                .iter()
                .map(|s| (name_ref(s.name.as_bytes()), s.func_hash, s.name.as_str()))
                .collect();
            let read = readable_all(&records);
            assert_eq!(read.len(), syms.len());
            // The same identity reads the same; a C++ function reads apart
            // from every other identity.
            let mut by_identity: HashMap<(u64, u64), &str> = HashMap::new();
            // Per name: the identities reading so, and whether each is C++.
            type Readers = Vec<((u64, u64), bool)>;
            let mut by_name: HashMap<&str, Readers> = HashMap::new();
            for (record, r) in records.iter().zip(&read) {
                let identity = (record.0, record.1);
                let seen = *by_identity.entry(identity).or_insert(r.name.as_str());
                assert_eq!(seen, r.name, "one function, two names");
                by_name.entry(r.name.as_str()).or_default().push((identity, is_itanium(record.2)));
            }
            for (name, sharing) in &by_name {
                let cxx = sharing.iter().filter(|s| s.1).map(|s| s.0);
                let other = sharing.iter().map(|s| s.0);
                for a in cxx {
                    assert!(other.clone().all(|b| a == b), "two functions read as `{name}`");
                }
            }
            let bases: Vec<&str> = read.iter().map(|r| r.base.as_str()).collect();
            for (sym, r) in syms.iter().zip(&read) {
                let (stem, variant, number) = split_suffix(&r.name);
                assert_eq!(stem, r.base, "{sym:?} -> {r:?}");
                if variant.is_some() || number.is_some() {
                    assert!(
                        bases.iter().filter(|b| **b == r.base).count() > 1,
                        "a suffix without a collision: {sym:?} -> {r:?}"
                    );
                }
                assert!(
                    r.name.len() <= sym.name.len().max(MAX_DEMANGLED) + 16,
                    "{} bytes from {} bytes",
                    r.name.len(),
                    sym.name.len()
                );
                match &sym.expect {
                    Expect::Cpp { path, shown, variant: own } => {
                        assert_eq!(&r.path, path, "{sym:?}");
                        assert_eq!(&r.base, shown, "{sym:?}");
                        if let Some(v) = variant {
                            assert_eq!(Some(v), *own, "{sym:?} -> {r:?}");
                        }
                    },
                    Expect::Rust { path } => {
                        assert_eq!(&r.path, path, "{sym:?}");
                        assert_eq!(&r.name, path, "{sym:?}");
                    },
                    Expect::Plain => {
                        assert_eq!(r.name, sym.name, "{sym:?}");
                        assert_eq!(r.path, sym.name, "{sym:?}");
                    },
                    Expect::Either => {
                        let symbol = sym.name.rsplit_once(':').map_or(sym.name.as_str(), |s| s.1);
                        // On a big stack too: the check demangles as deep.
                        let accepted = std::thread::scope(|scope| {
                            std::thread::Builder::new()
                                .stack_size(DEMANGLE_STACK)
                                .spawn_scoped(scope, || {
                                    cpp_demangle::Symbol::new(symbol.as_bytes()).is_ok()
                                        || rustc_demangle::try_demangle(symbol).is_ok()
                                })
                                .expect("a thread")
                                .join()
                                .expect("no panic")
                        });
                        if !accepted {
                            assert_eq!(r.base, sym.name, "{sym:?}");
                        }
                    },
                }
            }
        });
        report.assert_passed();
    }

    fn hex(d: [u8; 16]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The reported case: C++ names stayed mangled, and a local function
    /// lost its file.
    #[test]
    fn cxx_names_read_demangled_with_their_file() {
        let read = |name: &str| {
            let r = readable_all(&[(name_ref(name.as_bytes()), 0, name)]).remove(0);
            (r.name, r.path)
        };
        let both = |name: &str, path: &str| (name.to_string(), path.to_string());
        assert_eq!(
            read("ada.cpp:_ZN3ada7helpersL4trimEv"),
            both("ada.cpp: ada::helpers::trim()", "ada::helpers::trim")
        );
        assert_eq!(
            read("_ZNK3ada14url_aggregator8get_hrefEv"),
            both("ada::url_aggregator::get_href() const", "ada::url_aggregator::get_href")
        );
        assert_eq!(read("x.cc:_Z9free_funcv"), both("x.cc: free_func()", "free_func"));
        // Rust and C read as before.
        assert_eq!(
            read("_ZN4core3fmt5write17h0123456789abcdefE"),
            both("core::fmt::write", "core::fmt::write")
        );
        assert_eq!(read("src/lib.rs:_ZN3foo3barE"), both("foo::bar", "foo::bar"));
        assert_eq!(read("_RNvCs1234_7mycrate4main"), both("mycrate::main", "mycrate::main"));
        assert_eq!(
            read("sqlite3.c:sqlite3VdbeExec"),
            both("sqlite3.c:sqlite3VdbeExec", "sqlite3.c:sqlite3VdbeExec")
        );
        // A few hundred bytes that would demangle to hundreds of megabytes.
        let huge = doubling(24);
        assert_eq!(read(&huge), both(&huge, &huge));
        // Nesting as deep as cpp_demangle accepts, which overflowed a test
        // thread's stack in a debug build.
        let deep = format!("_Z1fILi1EEvDT{}fp_E", "ng".repeat(85));
        assert!(read(&deep).0.starts_with("f<1>(decltype"), "{:?}", read(&deep));
        // Destructor variants, and one symbol under two hashes.
        let records = [
            (1, 0, "_ZNSt16invalid_argumentD1Ev"),
            (2, 0, "_ZNSt16invalid_argumentD0Ev"),
            (3, 0, "_ZNSt16invalid_argumentD2Ev"),
            (4, 7, "_Z1fv"),
            (4, 5, "_Z1fv"),
            (4, 5, "_Z1fv"),
            // Copies of a Rust function read as before.
            (5, 1, "a.rs:_ZN3foo3barE"),
            (6, 1, "b.rs:_ZN3foo3barE"),
        ];
        let names: Vec<String> = readable_all(&records).into_iter().map(|r| r.name).collect();
        assert_eq!(
            names,
            [
                "std::invalid_argument::~invalid_argument() [D1]",
                "std::invalid_argument::~invalid_argument() [D0]",
                "std::invalid_argument::~invalid_argument() [D2]",
                "f()#2",
                "f()#1",
                "f()#1",
                "foo::bar",
                "foo::bar",
            ]
        );
    }

    /// Every defined C++ symbol of the host's libstdc++ (the spike's 5301
    /// on Amazon Linux 2) reads demangled and apart; prints how the
    /// collisions were told apart. Skipped without a libstdc++.
    #[test]
    fn libstdcxx_symbols_read_demangled_and_apart() {
        let corpus = libstdcxx();
        if corpus.is_empty() {
            eprintln!("no libstdc++.so.6 found; skipped");
            return;
        }
        let records: Vec<(u64, u64, &str)> =
            corpus.iter().map(|s| (name_ref(s.as_bytes()), 0, s.as_str())).collect();
        let read = readable_all(&records);
        let demangled = read.iter().zip(corpus).filter(|(r, s)| r.base != **s).count();
        let distinct: HashSet<&str> = read.iter().map(|r| r.name.as_str()).collect();
        let mut bases: HashMap<&str, usize> = HashMap::new();
        let mut paths: HashMap<&str, usize> = HashMap::new();
        for r in &read {
            *bases.entry(r.base.as_str()).or_default() += 1;
            *paths.entry(r.path.as_str()).or_default() += 1;
        }
        let shared = |m: &HashMap<&str, usize>| {
            let groups: Vec<usize> = m.values().copied().filter(|n| *n > 1).collect();
            (groups.iter().sum::<usize>(), groups.len())
        };
        let variants = read.iter().filter(|r| split_suffix(&r.name).1.is_some()).count();
        let numbered = read.iter().filter(|r| split_suffix(&r.name).2.is_some()).count();
        let longest = read.iter().map(|r| r.name.len()).max().unwrap_or(0);
        eprintln!(
            "symbols {}; demangled {demangled}; distinct names {}; with parameters {:?} symbols in groups sharing a name; paths {:?}; told apart by variant {variants}, by number {numbered}; longest name {longest} bytes",
            corpus.len(),
            distinct.len(),
            shared(&bases),
            shared(&paths)
        );
        assert_eq!(distinct.len(), corpus.len());
        // All of the spike's corpus demangles; a newer libstdc++ may hold
        // symbols cpp_demangle does not know, so this asks for most.
        assert!(demangled * 10 >= corpus.len() * 9, "{demangled} of {}", corpus.len());
    }

    #[test]
    fn instantiations_share_a_definition() {
        let definitions: [(&str, &[&str]); 6] = [
            (
                // A closure of `a::f`, for a trait object, a function pointer and `_`.
                "a::vf#::C#",
                &[
                    "_RNCINvCs4ENdUi5qgPG_1a1fDG_INtNtNtCsjIpoRzUjyHQ_4core3ops8function2FnTRL0_hEEp6OutputRL0_hEL_E0B4_",
                    "_RNCINvCs4ENdUi5qgPG_1a1fFG_UK8C_unwindRL0_ePhOSxEThQbEE0B4_",
                    "_RNCINvCs4ENdUi5qgPG_1a1fpE0B4_",
                ],
            ),
            (
                // `a::k::<'<', -3, 4>` and `a::k::<_, _, _>`, of two builds of `a`.
                "a::vk#",
                &["_RINvCs4ENdUi5qgPG_1a1kKc3c_Kan3_Kj4_EB2_", "_RINvCs9ENdUi5qgPG_1a1kKpKpKpEB2_"],
            ),
            ("a::tgröße#::t_3d#::vf#", &["_RINvNtNtCs4ENdUi5qgPG_1au9gre_6ka8i3__3d1fhEB4_"]),
            (
                // A method that the trait provides, for `t::Sq` and for `_`.
                "geo::tShape#::vdescribe#",
                &[
                    "_RNvYNtCsioAtl7YS8i6_1t2SqNtCsg0mqAflEUTN_3geo5Shape8describeB4_",
                    "_RNvYpNtCsg0mqAflEUTN_3geo5Shape8describeB5_",
                ],
            ),
            // Two impls of one trait by one macro: `impl<T> PartialEq<Wr<u16>>
            // for Both<T, u16>`, for `i64` and for `_`, and the same for `u32`.
            (
                "conv::I#sk_::veq#",
                &[
                    "_RNvXsk_CsahIAEWYdudw_4convINtB5_4BothxtEINtNtCsjIpoRzUjyHQ_4core3cmp9PartialEqINtB5_2WrtEE2eqCs2ZcE9zVa1Nt_1t",
                    "_RNvXINICsahIAEWYdudw_4convsk_0pEINtB5_4BothptEINtNtCsjIpoRzUjyHQ_4core3cmp9PartialEqINtB5_2WrtEE2eqB5_",
                ],
            ),
            (
                "conv::I#sl_::veq#",
                &[
                    "_RNvXINICsahIAEWYdudw_4convsl_0pEINtB5_4BothpmEINtNtCsjIpoRzUjyHQ_4core3cmp9PartialEqINtB5_2WrmEE2eqB5_",
                ],
            ),
        ];
        for (path, names) in definitions {
            for name in names {
                assert_eq!(definition(name).as_deref(), Some(path), "{name}");
            }
        }
        // The encoded spelling of `café` is itself a valid, distinct identifier.
        assert_ne!(definition("_RNvC1au7caf_dma"), definition("_RNvC1a7caf_dma"));
        // A worker binary's names are untrusted: deep nesting, length and back
        // references are bounded.
        let nested = |depth: usize| format!("_RINvC1a1f{}pE", "S".repeat(depth));
        assert_eq!(definition(&nested(MAX_V0_DEPTH / 2)).as_deref(), Some("a::vf#"));
        assert_eq!(definition(&nested(100_000)), None, "nested deeper than MAX_V0_DEPTH");
        let long = format!("_RNvC1a{}{}", MAX_V0_SYMBOL, "x".repeat(MAX_V0_SYMBOL));
        assert_eq!(definition(&long), None, "longer than MAX_V0_SYMBOL");
        // Reading consumes fuel and stops when it runs out.
        let fuel = std::cell::Cell::new(8);
        let mut reader = V0 { symbol: "NvC1a1f", at: 0, depth: 0, fuel: &fuel };
        assert_eq!(reader.path(Some(&mut String::new())), None, "out of fuel");
        fuel.set(64);
        let mut reader = V0 { symbol: "NvC1a1f", at: 0, depth: 0, fuel: &fuel };
        assert_eq!(reader.path(Some(&mut String::new())), Some(()), "with fuel to spare");
        // A back reference on the definition's path (a provided trait method: `Y`, the
        // type, then the trait's path, `B4_` back to the crate `a`) is read again, on
        // the same fuel: so following it costs what reading its target costs.
        let burned = |symbol: &str, out: bool| {
            let fuel = std::cell::Cell::new(V0_FUEL);
            let mut path = String::new();
            let mut reader = V0 { symbol, at: 0, depth: 0, fuel: &fuel };
            reader.path(out.then_some(&mut path)).expect("a path");
            (V0_FUEL - fuel.get(), path)
        };
        let symbol = "NvYNtC1a1TNtB4_2Tr1f";
        let (followed, path) = burned(symbol, true);
        assert_eq!(path, "a::tTr#::vf#");
        let (skipped, _) = burned(symbol, false);
        let (target, _) = burned("C1a", false);
        assert!(followed >= skipped + target, "{followed} < {skipped} + {target}");
        for name in ["main", "_ZN3foo3barE", "_RNvB_3foo", "_RNvC1a", "_RN"] {
            assert_eq!(definition(name), None);
        }
    }

    #[test]
    fn md5_matches_reference_vectors() {
        assert_eq!(hex(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(md5(b"The quick brown fox jumps over the lazy dog")),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        let long = "a".repeat(200);
        assert_eq!(hex(md5(long.as_bytes())), "887f30b43b2867f4a9accceee7d16e6c");
    }

    #[test]
    fn names_blob_round_trip_uncompressed() {
        let payload = b"main\x01foo::bar";
        let mut blob = vec![payload.len() as u8, 0];
        blob.extend_from_slice(payload);
        let names = parse(&blob);
        assert_eq!(names, vec!["main", "foo::bar"]);
        let map = by_ref(names);
        assert_eq!(map[&name_ref(b"main")], "main");
    }

    /// A chunk inflates to at most the size it declares: a few hundred bytes
    /// that would inflate to megabytes give no names instead.
    #[test]
    fn a_chunk_inflates_no_further_than_its_declared_size() {
        let bomb = vec![b'a'; 8 << 20];
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&bomb, 10);
        assert!(compressed.len() < 64 << 10, "{} bytes", compressed.len());
        let mut blob = Vec::new();
        put_uleb(&mut blob, 16);
        put_uleb(&mut blob, compressed.len() as u64);
        blob.extend_from_slice(&compressed);
        let names = parse(&blob);
        assert!(
            names.iter().map(String::len).sum::<usize>() <= 16,
            "{} bytes of names from a chunk declaring 16",
            names.iter().map(String::len).sum::<usize>()
        );
        // A declared size too large to be one is no chunk either, not a panic.
        let mut blob = Vec::new();
        put_uleb(&mut blob, u64::MAX);
        put_uleb(&mut blob, 0);
        blob.extend_from_slice(b"main");
        assert!(parse(&blob).len() <= 1);
        // Chunks that fail to inflate are charged their limit: past the budget,
        // no chunk is inflated at all.
        let mut blob = Vec::new();
        for _ in 0..3 {
            put_uleb(&mut blob, (MAX_NAMES / 2) as u64);
            put_uleb(&mut blob, compressed.len() as u64);
            blob.extend_from_slice(&compressed[..compressed.len() - 4]);
        }
        put_uleb(&mut blob, 4);
        put_uleb(&mut blob, 0);
        blob.extend_from_slice(b"main");
        assert!(parse(&blob).is_empty(), "the budget was spent by the failed chunks");
    }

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

    #[test]
    fn names_blob_round_trip_compressed() {
        let payload = b"_ZN3foo3barE\x01baz";
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(payload, 6);
        let mut blob = vec![payload.len() as u8, compressed.len() as u8];
        blob.extend_from_slice(&compressed);
        assert_eq!(parse(&blob), vec!["_ZN3foo3barE", "baz"]);
        assert_eq!(readable("src/lib.rs:_ZN3foo3barE", true).name, "foo::bar");
    }
}
