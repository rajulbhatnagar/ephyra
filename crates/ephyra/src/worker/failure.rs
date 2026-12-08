// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! What went wrong with a worker, how it reads, and the panic sites that keep each kind
//! of failure apart.

use std::{
    fmt,
    io,
    time::Duration,
};

use super::sys;

/// How a worker process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// It exited with this status code.
    Code(i32),
    /// A signal killed it.
    Signal {
        /// The signal number.
        number: i32,
        /// The kernel wrote a core dump.
        core_dumped: bool,
    },
    /// Its status is unknown: something else in this process reaped it.
    Unknown,
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Exit::Code(code) => write!(f, "exited with code {code}"),
            Exit::Signal { number, core_dumped } => {
                match sys::signal_name(number) {
                    Some(name) => write!(f, "was killed by {name} (signal {number}")?,
                    None => write!(f, "was killed by signal {number}")?,
                }
                match (sys::signal_name(number).is_some(), core_dumped) {
                    (true, true) => f.write_str(", core dumped)"),
                    (true, false) => f.write_str(")"),
                    (false, true) => f.write_str(" (core dumped)"),
                    (false, false) => Ok(()),
                }
            },
            Exit::Unknown => f.write_str("ended with an unknown status"),
        }
    }
}

/// The kind of a [`WorkerFailure`].
#[derive(Debug)]
#[non_exhaustive]
pub enum FailureKind {
    /// The worker died while a request was in flight.
    Crashed {
        /// How it ended.
        exit: Exit,
    },
    /// The worker did not reply within its time limit; its process group was killed.
    TimedOut {
        /// The limit it had.
        after: Duration,
    },
    /// The worker broke the protocol: a reply that is not a JSON object with the
    /// request's `id` and an `output`, a line longer than
    /// [`max_message`](super::WorkerSpec::max_message), output between requests, or
    /// closing its stdout or stdin while running. The worker was killed.
    Protocol {
        /// What it did.
        detail: String,
    },
    /// The worker could not be started.
    Spawn(io::Error),
}

/// A worker failure: what the worker did, the tail of its stderr, and how many requests
/// it had answered before. Inside a property, [`fail`](Self::fail) turns it into a
/// failure of the property, with a signature of its own for each kind and common signal.
#[derive(Debug)]
pub struct WorkerFailure {
    /// What went wrong.
    pub kind: FailureKind,
    /// The id of the request in flight (0 for a failure to start).
    pub request: u64,
    /// How many requests this worker process had answered before this one: a failure
    /// that needs a long history may not reproduce on a fresh worker.
    pub served: u64,
    /// The last bytes the worker wrote to stderr, at most
    /// [`stderr_tail`](super::WorkerSpec::stderr_tail) of them, escaped.
    pub stderr: Tail,
}

/// The kept end of a worker's stderr: the last `kept` bytes of `total`, escaped as
/// [`escape`] does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tail {
    /// The escaped text.
    pub text: String,
    /// How many raw bytes were kept.
    pub kept: usize,
    /// How many bytes the worker wrote to stderr in all.
    pub total: u64,
}

impl WorkerFailure {
    /// The name this failure groups under when a run looks for several
    /// ([`Config::failures`](crate::Config::failures) above 1).
    pub fn signature(&self) -> String {
        match &self.kind {
            FailureKind::Crashed { exit: Exit::Code(code) } => {
                format!("worker exited with code {code}")
            },
            FailureKind::Crashed { exit: Exit::Signal { number, .. } } => {
                match sys::signal_name(*number) {
                    Some(name) => format!("worker killed by {name}"),
                    None => format!("worker killed by signal {number}"),
                }
            },
            FailureKind::Crashed { exit: Exit::Unknown } => "worker ended".to_string(),
            FailureKind::TimedOut { .. } => "worker timed out".to_string(),
            FailureKind::Protocol { .. } => "worker protocol error".to_string(),
            FailureKind::Spawn(_) => "worker did not start".to_string(),
        }
    }

    /// Whether this failure could have been caused by what the worker did after its last
    /// reply, before the request was written: a death, a stray line or a closed stdout
    /// that arrived too late to be seen between requests.
    pub(super) fn may_predate_request(&self) -> bool {
        matches!(self.kind, FailureKind::Crashed { .. } | FailureKind::Protocol { .. })
    }

    /// What the worker did, in a few words, for a warning.
    pub(super) fn what(&self) -> String {
        match &self.kind {
            FailureKind::Crashed { exit } => format!("worker {exit}"),
            FailureKind::TimedOut { after } => format!("worker timed out after {}", millis(*after)),
            FailureKind::Protocol { detail } => format!("worker broke the protocol ({detail})"),
            FailureKind::Spawn(error) => format!("worker did not start ({error})"),
        }
    }

    /// Fail the current property with this failure: panic with its message, from a site
    /// of its own for each kind (a crash by SIGSEGV, SIGABRT, SIGBUS, SIGFPE or SIGILL,
    /// by any other signal, a nonzero exit, a timeout, a protocol error, a failure to
    /// start), after naming it with [`signature`](crate::signature). Shrinking keeps
    /// only candidates that fail at the same site, so a crash never shrinks into a hang,
    /// nor a SIGABRT into a SIGSEGV.
    pub fn fail(self) -> ! {
        crate::signature(self.signature());
        let message = self.to_string();
        match &self.kind {
            FailureKind::Crashed { exit: Exit::Signal { number, .. } } => {
                match *number {
                    sys::SEGV => sites::segv(message),
                    sys::ABRT => sites::abrt(message),
                    sys::BUS => sites::bus(message),
                    sys::FPE => sites::fpe(message),
                    sys::ILL => sites::ill(message),
                    _ => sites::signal(message),
                }
            },
            FailureKind::Crashed { exit: Exit::Code(_) | Exit::Unknown } => sites::exit(message),
            FailureKind::TimedOut { .. } => sites::timeout(message),
            FailureKind::Protocol { .. } => sites::protocol(message),
            FailureKind::Spawn(_) => sites::spawn(message),
        }
    }
}

/// One panic site per kind: at `failures = 1` the runner tells failures apart by their
/// panic site, so each kind needs a line of its own. Not `#[track_caller]`, for that
/// reason.
mod sites {
    #[inline(never)]
    #[cold]
    pub(super) fn segv(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn abrt(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn bus(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn fpe(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn ill(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn signal(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn exit(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn timeout(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn protocol(message: String) -> ! {
        panic!("{message}")
    }
    #[inline(never)]
    #[cold]
    pub(super) fn spawn(message: String) -> ! {
        panic!("{message}")
    }
}

impl fmt::Display for WorkerFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (request, served) = (self.request, self.served);
        let at = format!(
            "on request {request}, after answering {served} request{} since it started",
            if served == 1 { "" } else { "s" }
        );
        match &self.kind {
            FailureKind::Crashed { exit } => write!(f, "worker {exit} {at}")?,
            FailureKind::TimedOut { after } => {
                write!(
                    f,
                    "worker timed out {at}: no reply within {}, so its process group was killed",
                    millis(*after)
                )?;
            },
            FailureKind::Protocol { detail } => {
                write!(f, "worker broke the protocol {at}: {detail}")?;
            },
            FailureKind::Spawn(error) => write!(f, "worker did not start: {error}")?,
        }
        if self.stderr.total == 0 {
            return f.write_str("; its stderr was empty");
        }
        write!(f, "\n  stderr (last {} of {} bytes):", self.stderr.kept, self.stderr.total)?;
        // Each line behind a gutter, so worker output cannot pass for report lines.
        let text = self.stderr.text.strip_suffix('\n').unwrap_or(&self.stderr.text);
        for line in text.split('\n') {
            write!(f, "\n    | {line}")?;
        }
        Ok(())
    }
}

impl std::error::Error for WorkerFailure {}

/// A duration in whole milliseconds, as the request's `deadline_ms` has it.
pub(super) fn millis(d: Duration) -> String {
    format!("{} ms", d.as_millis())
}

/// Escape untrusted bytes for a report: printable text stays, `\n` and `\t` stay, a
/// backslash doubles, an ASCII control character or a byte that is not UTF-8 becomes
/// `\xNN`, and a Unicode control character, format character (bidirectional marks,
/// zero-width characters, tags) or line separator becomes `\u{N}`. Nothing a worker writes can then move the cursor, recolour a terminal or
/// reorder the text around it.
pub fn escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\n' | '\t' => out.push(c),
                '\\' => out.push_str("\\\\"),
                c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
                c if c.is_control() || is_format(c) => {
                    out.push_str(&format!("\\u{{{:x}}}", c as u32));
                },
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// Invisible characters that change how the text around them reads: Unicode's format
/// characters (general category Cf: soft hyphen, zero-width and bidirectional marks,
/// embeddings, overrides and isolates, the byte order mark, tag characters...) and the
/// line and paragraph separators.
fn is_format(c: char) -> bool {
    matches!(
        c as u32,
        0x00ad
            | 0x0600..=0x0605
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x0890..=0x0891
            | 0x08e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x110bd
            | 0x110cd
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
    )
}

/// Text that quotes what a worker wrote (a serde error), escaped onto one line and cut
/// to a bounded length.
pub(super) fn bounded(text: &str) -> String {
    const SHOWN: usize = 240;
    let escaped = escape(text.as_bytes()).replace('\n', "\\n");
    if escaped.len() <= SHOWN {
        return escaped;
    }
    let mut end = SHOWN;
    while !escaped.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &escaped[..end], text.len())
}

/// A bounded excerpt of a line a worker wrote, for a protocol error.
pub(super) fn excerpt(bytes: &[u8]) -> String {
    const SHOWN: usize = 120;
    if bytes.len() <= SHOWN {
        format!("\"{}\"", escape(bytes).replace('\n', "\\n"))
    } else {
        format!(
            "\"{}\"... ({} bytes)",
            escape(&bytes[..SHOWN]).replace('\n', "\\n"),
            bytes.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_keeps_text_and_neutralises_controls() {
        assert_eq!(escape(b"plain\ttext\n"), "plain\ttext\n");
        assert_eq!(escape(b"\x1b[31mred\r"), "\\x1b[31mred\\x0d");
        assert_eq!(escape(b"a\\b"), "a\\\\b");
        assert_eq!(escape(b"\xff\xfe"), "\\xff\\xfe");
        assert_eq!(escape("é\u{202e}\u{85}".as_bytes()), "é\\u{202e}\\u{85}");
        assert_eq!(escape("\u{61c}\u{ad}\u{e0041}".as_bytes()), "\\u{61c}\\u{ad}\\u{e0041}");
        // A cut through a character: its bytes are escaped one by one.
        assert_eq!(escape(&"é".as_bytes()[1..]), "\\xa9");
    }

    #[test]
    fn quoted_text_is_bounded() {
        assert_eq!(bounded("a\nb"), "a\\nb");
        let long = format!("invalid type: string \"{}\"", "é".repeat(500));
        let cut = bounded(&long);
        assert!(cut.len() < 300, "{cut}");
        assert!(cut.ends_with(&format!("... ({} bytes)", long.len())), "{cut}");
    }

    #[test]
    fn exits_read_as_what_happened() {
        assert_eq!(Exit::Code(3).to_string(), "exited with code 3");
        let segv = Exit::Signal { number: 11, core_dumped: true };
        assert_eq!(segv.to_string(), "was killed by SIGSEGV (signal 11, core dumped)");
        let odd = Exit::Signal { number: 40, core_dumped: false };
        assert_eq!(odd.to_string(), "was killed by signal 40");
    }
}
