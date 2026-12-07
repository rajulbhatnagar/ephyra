// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! One property: **`ephyra visualize` answers only requests addressed to itself, and
//! changes state only for its own page.**
//!
//! The server binds `127.0.0.1`, but a browser can still reach it through a name the
//! attacker controls (DNS rebinding: `evil.example` resolves to `127.0.0.1`), and any page
//! on another local port is a different origin. So every request must name the server in
//! its `Host` (`127.0.0.1`, `localhost` or `[::1]`, with the bound port), and a POST that
//! carries an `Origin` must come from that same origin, exact port included. A refused
//! request gets 403 and changes nothing.
//!
//! Hosts and origins are built from parts (a name, a port, a scheme), each drawn from a
//! pool that starts with its edges: the allowed names in other cases, trailing dots,
//! unbracketed IPv6, look-alike names, the neighbouring ports, no port, `null`. Whether a
//! request must be served follows from the parts, not from a copy of the server's check.
//!
//! See CONTRIBUTING.md, "Bugs: a property for the class, and a regression entry".

use std::{
    fs,
    io::{
        Read,
        Write,
    },
    net::TcpStream,
    time::Duration,
};

use {
    ephyra::{
        Config,
        Source,
        check,
    },
    ephyra_cli::serve::{
        Options,
        start,
    },
};

/// The names a `Host` or `Origin` can carry; the first three name the server (in any
/// case), every other one does not.
const NAMES: &[&str] = &[
    "127.0.0.1",
    "localhost",
    "[::1]",
    "LOCALHOST",
    "LocalHost",
    "localhost.",
    "127.0.0.1.",
    "::1",
    "[::1",
    "127.0.0.2",
    "0.0.0.0",
    "[::]",
    "[::ffff:127.0.0.1]",
    "evil.example",
    "localhost.evil.example",
    "127.0.0.1.nip.io",
    "sub.localhost",
    "",
    " ",
];

/// Whether `name` names the server, as a browser addressing it would write it.
fn names_the_server(name: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// The port part of an authority.
#[derive(Clone, Debug)]
enum Port {
    /// The bound port.
    Bound,
    /// No `:port` at all (the scheme's default, 80).
    Absent,
    /// `:` with nothing after it.
    Empty,
    /// The bound port plus this offset (never 0).
    Off(i32),
    /// The bound port with a leading zero.
    LeadingZero,
    /// A fixed port.
    Fixed(u16),
}

impl Port {
    fn render(&self, bound: u16) -> String {
        match self {
            Port::Bound => format!(":{bound}"),
            Port::Absent => String::new(),
            Port::Empty => ":".to_string(),
            Port::Off(d) => format!(":{}", (i32::from(bound) + d).rem_euclid(65536)),
            Port::LeadingZero => format!(":0{bound}"),
            Port::Fixed(p) => format!(":{p}"),
        }
    }

    /// Whether this port addresses the server on `bound`.
    fn is_bound(&self, bound: u16) -> bool {
        match self {
            Port::Bound => true,
            Port::Absent => bound == 80,
            Port::Off(d) => (i32::from(bound) + d).rem_euclid(65536) == i32::from(bound),
            Port::Fixed(p) => *p == bound,
            Port::Empty | Port::LeadingZero => false,
        }
    }
}

/// A port other than the bound one, mostly (`Fixed` can hit it by chance).
fn port(g: &mut Source) -> Port {
    match g.int(0u8..5) {
        0 => Port::Absent,
        1 => Port::Off(*g.pick(&[1, -1, 2, 1000])),
        2 => Port::Empty,
        3 => Port::LeadingZero,
        _ => Port::Fixed(*g.pick(&[80, 0, 443, 7878, 65535, 8080])),
    }
}

/// A name and port, e.g. `localhost:7878`.
#[derive(Clone, Debug)]
struct Authority {
    name: &'static str,
    port: Port,
}

impl Authority {
    fn render(&self, bound: u16) -> String {
        format!("{}{}", self.name, self.port.render(bound))
    }

    fn is_the_server(&self, bound: u16) -> bool {
        names_the_server(self.name) && self.port.is_bound(bound)
    }
}

/// The server's own authority, or one part away from it (a wrong name or a wrong port),
/// or anything: a refused request is most telling when everything else in it is right.
fn authority(g: &mut Source) -> Authority {
    let own = NAMES[g.index(3)];
    match g.int(0u8..5) {
        0 | 1 => Authority { name: own, port: Port::Bound },
        2 => Authority { name: own, port: port(g) },
        3 => Authority { name: *g.pick(NAMES), port: Port::Bound },
        _ => Authority { name: *g.pick(NAMES), port: port(g) },
    }
}

/// The `Origin` a request carries.
#[derive(Clone, Debug)]
enum Origin {
    Absent,
    Null,
    Url { scheme: &'static str, authority: Authority },
}

impl Origin {
    fn render(&self, bound: u16) -> Option<String> {
        match self {
            Origin::Absent => None,
            Origin::Null => Some("null".to_string()),
            Origin::Url { scheme, authority } => {
                Some(format!("{scheme}://{}", authority.render(bound)))
            },
        }
    }

    /// Whether a POST with this origin comes from the server's own page (or from no
    /// browser at all: browsers send `Origin` on every POST).
    fn is_own_page(&self, bound: u16) -> bool {
        match self {
            Origin::Absent => true,
            Origin::Null => false,
            Origin::Url { scheme, authority } => {
                *scheme == "http" && authority.is_the_server(bound)
            },
        }
    }
}

/// One request: its `Host` headers (none, one, or two), method and origin.
#[derive(Clone, Debug)]
struct Case {
    hosts: Vec<Authority>,
    post: bool,
    origin: Origin,
}

fn case(g: &mut Source) -> Case {
    let hosts = match g.int(0u8..10) {
        0 => Vec::new(),
        1 => vec![authority(g), authority(g)],
        _ => vec![authority(g)],
    };
    let origin = match g.int(0u8..6) {
        0 => Origin::Absent,
        1 => Origin::Null,
        _ => Origin::Url {
            scheme: *g.pick(&["http", "http", "https", "ws"]),
            authority: authority(g),
        },
    };
    Case { hosts, post: g.bool(), origin }
}

fn send(addr: std::net::SocketAddr, raw: &str) -> Result<u16, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    stream.write_all(raw.as_bytes()).map_err(|e| e.to_string())?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(|e| e.to_string())?;
    response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("no status in {response:?}"))
}

#[test]
fn visualize_answers_only_requests_addressed_to_itself() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("coverage")).unwrap();
    fs::write(dir.path().join("coverage/demo.html"), "<html>demo</html>").unwrap();
    let targets = dir.path().join("targets.jsonl");
    let server =
        start(Options { dir: dir.path().to_path_buf(), port: 0, ..Options::default() }).unwrap();
    let addr = server.addr();
    let bound = addr.port();
    let lines = || fs::read_to_string(&targets).map_or(0, |t| t.lines().count());

    let cases = Config::default().seed(0x7155).tests(300).no_regressions();
    check(&cases, case, |case| -> Result<(), String> {
        let mut head = String::new();
        for host in &case.hosts {
            head.push_str(&format!("Host: {}\r\n", host.render(bound)));
        }
        if let Some(origin) = case.origin.render(bound) {
            head.push_str(&format!("Origin: {origin}\r\n"));
        }
        let addressed = matches!(case.hosts.as_slice(), [host] if host.is_the_server(bound));
        let served = addressed && (!case.post || case.origin.is_own_page(bound));
        let before = lines();
        let raw = if case.post {
            let body = "{\"file\":\"src/lib.rs\",\"begin_line\":1,\"end_line\":2}";
            format!(
                "POST /api/targets HTTP/1.1\r\n{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        } else {
            format!("GET /grid/demo.html HTTP/1.1\r\n{head}\r\n")
        };
        let status = send(addr, &raw)?;
        let added = lines() - before;
        let expected = if served { 200 } else { 403 };
        if status != expected {
            return Err(format!("{raw:?} got {status}, expected {expected}"));
        }
        let expected_added = usize::from(served && case.post);
        if added != expected_added {
            return Err(format!("{raw:?} added {added} targets, expected {expected_added}"));
        }
        Ok(())
    })
    .assert_passed();
    server.stop();
}
