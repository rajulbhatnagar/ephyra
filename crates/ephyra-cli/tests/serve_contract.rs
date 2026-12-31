// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! One property: **`ephyra visualize` answers only requests addressed to itself, and
//! changes state only for its own page.**
//!
//! The server binds `127.0.0.1`, but a browser can still reach it through a name the
//! attacker controls (DNS rebinding: `evil.example` resolves to `127.0.0.1`), and any page
//! on another local port, or on another loopback name, is a different origin. So every
//! request must name the server in its one `Host` (`127.0.0.1` or `localhost`, with the
//! bound port; not `[::1]`, where another process can hold the port), and a POST that carries an `Origin` must come from the origin it
//! is addressed to: `http://` and that same `Host`. A refused request gets 403 and changes
//! nothing, and a served one gets its route's answer; on every route but `/api/events`,
//! which streams once served (`serve.rs` tests refuse it by name).
//!
//! Hosts and origins are built from parts (a name, a port, a scheme), each drawn from a
//! pool that starts with its edges: the allowed names in other cases, trailing dots,
//! unbracketed IPv6, look-alike names, the neighbouring ports, the bound port with
//! something after it, no port, `null`, two headers. Whether a request must be served
//! follows from the parts, not from a copy of the server's check.
//!
//! See CONTRIBUTING.md, "Bugs: a property for the class, and a regression entry".

use std::{
    fs,
    io::{
        Read,
        Write,
    },
    net::{
        SocketAddr,
        TcpStream,
    },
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

/// Whether `name` names the server, as a browser addressing it would write it. It
/// listens on `127.0.0.1`, so `[::1]` is another address.
fn names_the_server(name: &str) -> bool {
    ["127.0.0.1", "localhost"].iter().any(|n| n.eq_ignore_ascii_case(name))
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
    /// The bound port with this after it: the right authority is a prefix of the value.
    Suffixed(&'static str),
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
            Port::Suffixed(tail) => format!(":{bound}{tail}"),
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
            Port::Empty | Port::LeadingZero | Port::Suffixed(_) => false,
        }
    }
}

/// A port other than the bound one, mostly (`Fixed` can hit it by chance).
fn port(g: &mut Source) -> Port {
    match g.int(0u8..6) {
        0 => Port::Absent,
        1 => Port::Off(*g.pick(&[1, -1, 2, 1000])),
        2 => Port::Empty,
        3 => Port::LeadingZero,
        4 => Port::Suffixed(g.pick::<&str>(&["0", "9", ".", "/", "@evil.example", ":1"])),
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
        3 => Authority { name: g.pick::<&str>(NAMES), port: Port::Bound },
        _ => Authority { name: g.pick::<&str>(NAMES), port: port(g) },
    }
}

/// An `Origin` header value.
#[derive(Clone, Debug)]
enum Origin {
    Null,
    Url { scheme: &'static str, authority: Authority },
}

impl Origin {
    fn render(&self, bound: u16) -> String {
        match self {
            Origin::Null => "null".to_string(),
            Origin::Url { scheme, authority } => format!("{scheme}://{}", authority.render(bound)),
        }
    }
}

/// Every route, by method and path, with its status when served. `/api/events` is left
/// out: once served it streams until the server stops. With a cargo that cannot start, a
/// run answers 400.
const ROUTES: &[(&str, &str, u16)] = &[
    ("GET", "/grid/demo.html", 200),
    ("GET", "/", 200),
    ("GET", "/api/state", 200),
    ("GET", "/api/run", 200),
    ("POST", "/api/targets", 200),
    ("POST", "/api/targets/clear", 200),
    ("POST", "/api/run", 400),
    ("POST", "/api/discover", 400),
];

/// One request: its `Host` headers (none, one, or two), route and `Origin` headers.
#[derive(Clone, Debug)]
struct Case {
    hosts: Vec<Authority>,
    route: (&'static str, &'static str, u16),
    origins: Vec<Origin>,
}

fn origin(g: &mut Source, hosts: &[Authority]) -> Origin {
    let schemes = ["http", "http", "https", "ws"];
    match (g.int(0u8..6), hosts.first()) {
        // The address the request is sent to, in the same or another scheme.
        (0..=2, Some(host)) => {
            Origin::Url { scheme: g.pick::<&str>(&schemes), authority: host.clone() }
        },
        (5, _) => Origin::Null,
        _ => Origin::Url { scheme: g.pick::<&str>(&schemes), authority: authority(g) },
    }
}

fn case(g: &mut Source) -> Case {
    let hosts = match g.int(0u8..10) {
        0 => Vec::new(),
        1 => vec![authority(g), authority(g)],
        _ => vec![authority(g)],
    };
    let route = *g.pick(ROUTES);
    let origins = match g.int(0u8..8) {
        0 | 1 => Vec::new(),
        2 => vec![origin(g, &hosts), origin(g, &hosts)],
        _ => vec![origin(g, &hosts)],
    };
    Case { hosts, route, origins }
}

impl Case {
    /// Whether the server must serve this request: one `Host` naming it, and for a POST no
    /// `Origin`, or one that is `http://` and that same `Host`.
    fn served(&self, bound: u16) -> bool {
        let [host] = self.hosts.as_slice() else {
            return false;
        };
        if !host.is_the_server(bound) {
            return false;
        }
        self.route.0 != "POST"
            || match self.origins.as_slice() {
                [] => true,
                [Origin::Url { scheme: "http", authority }] => {
                    authority.render(bound).eq_ignore_ascii_case(&host.render(bound))
                },
                _ => false,
            }
    }
}

fn send(addr: SocketAddr, raw: &str) -> Result<u16, String> {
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
    // A run that gets through fails to start (400) instead of running cargo.
    let cargo = dir.path().join("no-such-cargo");
    let options = Options { dir: dir.path().to_path_buf(), port: 0, cargo, ..Options::default() };
    let server = start(options).unwrap();
    let addr = server.addr();
    let bound = addr.port();
    let target = "{\"file\":\"src/lib.rs\",\"begin_line\":1,\"end_line\":2}";

    let cases = Config::default().seed(0x7155).tests(400).no_regressions();
    check(&cases, case, |case| -> Result<(), String> {
        // One target already there, so that a clear that got through shows.
        fs::write(&targets, format!("{target}\n")).unwrap();
        let mut head = String::new();
        for host in &case.hosts {
            head.push_str(&format!("Host: {}\r\n", host.render(bound)));
        }
        for origin in &case.origins {
            head.push_str(&format!("Origin: {}\r\n", origin.render(bound)));
        }
        let (method, path, answer) = case.route;
        let body = if method == "POST" { target } else { "" };
        let raw = format!(
            "{method} {path} HTTP/1.1\r\n{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let status = send(addr, &raw)?;
        let after = fs::read_to_string(&targets).unwrap_or_default().lines().count();
        let served = case.served(bound);
        let expected = if served { answer } else { 403 };
        if status != expected {
            return Err(format!("{raw:?} got {status}, expected {expected}"));
        }
        let expected_after = match (served, path) {
            (true, "/api/targets") => 2,
            (true, "/api/targets/clear") => 0,
            _ => 1,
        };
        if after != expected_after {
            return Err(format!("{raw:?} left {after} targets, expected {expected_after}"));
        }
        Ok(())
    })
    .assert_passed();
    server.stop();
}
