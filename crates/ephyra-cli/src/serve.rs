// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! `ephyra visualize`: a local page for evolving properties.
//!
//! Point it at the directory the runs write to (`.ephyra` by default)
//! and it serves the coverage grid pages found in `coverage/`, the latest
//! report per property from `reports.jsonl`, the targets in
//! `targets.jsonl`, and the tests it has discovered. From the page, any
//! property or test can be run again: the server starts `cargo` for it
//! with the coverage outputs pointed back at the directory, streams the
//! output, and the pages and reports refresh as the run writes them. A
//! grid page served this way gains "Run" and "Add to targets.jsonl"
//! buttons, so the loop is: pick a region, add it as a target, rewrite
//! the generator (or let an agent watching `targets.jsonl` do it), run,
//! see whether the target was reached.
//!
//! ```text
//! cargo run -p ephyra-cli -- visualize --cargo-args "--features coverage"
//! # then open http://127.0.0.1:7878/ and press "Discover tests" or "Run all"
//! ```
//!
//! Runs repeat the command the report's [`RunSpec`] records, in the
//! environment `run_env` builds: every artifact path pointed into the
//! directory, the project's rustc flags with `-C instrument-coverage` unless
//! `--no-instrument`, and [`Options::resolved_target_dir`]. Start the server
//! inside the workspace so `--package` resolves. "Discover tests" builds the
//! test binaries with `cargo test --no-run --message-format=json` and lists
//! their tests with `--list`, into `tests.json`.
//!
//! The server binds to `127.0.0.1` only and speaks plain HTTP/1.1 from
//! the standard library. Each request must have one `Host` naming
//! `127.0.0.1` or `localhost` on the listening port. A POST may omit
//! `Origin` or specify one HTTP origin, the one it is addressed to:
//! `http://` and its own `Host`, so a page served under the other name (or
//! by another process on `[::1]`) cannot start runs.
//! Pages include `X-Frame-Options: DENY` to prevent framing.
//!
//! The only thing it ever starts is `cargo`, on request, one run at a time.
//! A request names a package of the workspace and an example or a test. It
//! cannot add flags to the command: those come from [`Options::cargo_args`].

use std::{
    collections::{
        BTreeMap,
        hash_map::DefaultHasher,
    },
    fs,
    hash::{
        Hash,
        Hasher,
    },
    io::{
        self,
        BufRead,
        BufReader,
        Read,
        Write,
    },
    net::{
        SocketAddr,
        TcpListener,
        TcpStream,
    },
    path::{
        Path,
        PathBuf,
    },
    process::{
        Command,
        Stdio,
    },
    sync::{
        Arc,
        Mutex,
        MutexGuard,
        OnceLock,
        atomic::{
            AtomicBool,
            Ordering,
        },
    },
    thread::{
        self,
        JoinHandle,
    },
    time::{
        Duration,
        SystemTime,
        UNIX_EPOCH,
    },
};

use serde_json::{
    Value,
    json,
};

use ephyra::{
    config::{
        CoverageTarget,
        load_targets,
    },
    report::RunSpec,
};

/// Where to look, where to listen, and how to run cargo.
#[derive(Clone, Debug)]
pub struct Options {
    /// The directory test runs write to. Default `.ephyra`.
    pub dir: PathBuf,
    /// TCP port on 127.0.0.1; 0 picks a free one. Default 7878.
    pub port: u16,
    /// Extra arguments for every cargo invocation, e.g. `--features coverage`.
    pub cargo_args: Vec<String>,
    /// Add `-C instrument-coverage` to Cargo's rustc flags. Defaults to true.
    pub instrument: bool,
    /// Flags added to Cargo's rustc flags for runs, e.g. the link arguments
    /// of C or C++ linked into the test binary. They follow the flags Cargo
    /// would use (resolved as for [`instrument`](Self::instrument)), and
    /// `-C instrument-coverage` follows them.
    pub rustflags: Vec<String>,
    /// `CARGO_TARGET_DIR` for runs. Default: the environment's, else
    /// `target/cov`, so instrumented builds do not evict the normal ones.
    pub target_dir: Option<PathBuf>,
    /// The cargo executable. Default `cargo`.
    pub cargo: PathBuf,
    /// Additional environment variables applied to every Cargo run.
    pub environment: Vec<(String, String)>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            dir: PathBuf::from(".ephyra"),
            port: 7878,
            cargo_args: Vec::new(),
            instrument: true,
            rustflags: Vec::new(),
            target_dir: None,
            cargo: PathBuf::from("cargo"),
            environment: Vec::new(),
        }
    }
}

impl Options {
    /// The `CARGO_TARGET_DIR` runs use: [`target_dir`](Self::target_dir),
    /// else the environment's, else `target/cov`.
    pub fn resolved_target_dir(&self) -> PathBuf {
        self.target_dir
            .clone()
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("target/cov"))
    }
}

/// A running server; dropping it asks the accept loop to stop. A cargo
/// run in progress is left to finish.
pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// The bound address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The page's URL.
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Stop accepting and wait for the accept loop.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The output of the current (or last) cargo run.
struct RunLog {
    id: u64,
    name: String,
    command: String,
    started: u64,
    finished: Option<u64>,
    status: Option<i32>,
    lines: Vec<String>,
    dropped: u64,
}

const MAX_LOG_LINES: usize = 4000;

impl RunLog {
    fn running(&self) -> bool {
        self.finished.is_none()
    }

    fn push(&mut self, line: String) {
        if self.lines.len() >= MAX_LOG_LINES {
            self.lines.drain(..MAX_LOG_LINES / 4);
            self.dropped += (MAX_LOG_LINES / 4) as u64;
        }
        self.lines.push(line);
    }

    fn json(&self, with_lines: bool) -> Value {
        let mut value = json!({
            "id": self.id,
            "name": self.name,
            "command": self.command,
            "started": self.started,
            "finished": self.finished,
            "status": self.status,
            "running": self.running(),
            "line_count": self.lines.len() as u64 + self.dropped,
        });
        if with_lines {
            value["lines"] = json!(self.lines);
            value["dropped"] = json!(self.dropped);
        }
        value
    }
}

struct State {
    options: Options,
    stop: Arc<AtomicBool>,
    run: Mutex<Option<RunLog>>,
}

impl State {
    fn dir(&self) -> &Path {
        &self.options.dir
    }

    fn log(&self) -> MutexGuard<'_, Option<RunLog>> {
        self.run.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A workspace member and the features it declares.
/// A workspace package, as `cargo metadata` describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Member {
    pub name: String,
    pub features: Vec<String>,
    /// The directory of its `Cargo.toml`, where its tests run.
    pub manifest_dir: PathBuf,
    pub targets: Vec<Target>,
}

/// A build target of a package: its first kind (`test`, `bin`, ..., or a
/// crate type such as `lib` or `cdylib`), its name and its root source file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub kind: String,
    pub name: String,
    pub src_path: PathBuf,
}

impl Target {
    /// Whether it is the package's library. Cargo gives a library its crate
    /// types as kinds, in manifest order, so the first can be any of them.
    pub(crate) fn is_library(&self) -> bool {
        !matches!(self.kind.as_str(), "bin" | "example" | "test" | "bench" | "custom-build")
    }
}

/// The workspace's packages, from `cargo metadata` run in the current
/// directory; empty when cargo fails.
pub(crate) fn workspace_members(cargo: &Path) -> Vec<Member> {
    Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok())
        .and_then(|metadata| {
            Some(
                metadata
                    .get("packages")?
                    .as_array()?
                    .iter()
                    .filter_map(|package| {
                        let manifest = PathBuf::from(package.get("manifest_path")?.as_str()?);
                        Some(Member {
                            name: package.get("name")?.as_str()?.to_string(),
                            features: package
                                .get("features")?
                                .as_object()?
                                .keys()
                                .cloned()
                                .collect(),
                            manifest_dir: manifest.parent()?.to_path_buf(),
                            targets: package
                                .get("targets")?
                                .as_array()?
                                .iter()
                                .filter_map(|target| {
                                    Some(Target {
                                        kind: target.get("kind")?.get(0)?.as_str()?.to_string(),
                                        name: target.get("name")?.as_str()?.to_string(),
                                        src_path: PathBuf::from(target.get("src_path")?.as_str()?),
                                    })
                                })
                                .collect(),
                        })
                    })
                    .collect(),
            )
        })
        .unwrap_or_default()
}

/// The extra cargo arguments for a run of `package` (or of the whole
/// workspace): `--features` values a selected package does not declare are
/// dropped, since cargo refuses them, and each drop is explained.
pub(crate) fn cargo_args_for(
    package: Option<&str>,
    given: &[String],
    members: &[Member],
) -> (Vec<String>, Vec<String>) {
    let mut args = Vec::new();
    let mut features = Vec::new();
    let mut it = given.iter();
    while let Some(arg) = it.next() {
        let value = if arg == "--features" || arg == "-F" {
            it.next().map(String::as_str)
        } else if let Some(value) = arg.strip_prefix("--features=") {
            Some(value)
        } else {
            args.push(arg.clone());
            continue;
        };
        features.extend(value.unwrap_or_default().split([',', ' ']).filter(|f| !f.is_empty()));
    }
    let (kept, dropped): (Vec<&str>, Vec<&str>) = features.into_iter().partition(|feature| {
        let (owner, name) = feature.split_once('/').map_or((None, *feature), |(o, n)| (Some(o), n));
        let known = members.iter().any(|m| owner.is_none_or(|o| m.name == o));
        !known
            || members
                .iter()
                .filter(|m| package.is_none_or(|p| m.name == p))
                .filter(|m| owner.is_none_or(|o| m.name == o))
                .any(|m| m.features.iter().any(|f| f == name))
    });
    let notes = dropped
        .iter()
        .map(|feature| {
            format!(
                "  dropped --features {feature}: {} has no such feature",
                package.unwrap_or("no selected package")
            )
        })
        .collect();
    if !kept.is_empty() {
        args.push("--features".to_string());
        args.push(kept.join(","));
    }
    (args, notes)
}

/// Refuse a package that is not in the workspace. Cargo decides when the list
/// is not known: `cargo metadata` failed, or a given `--manifest-path` moves
/// the runs to another workspace.
fn check_package(package: &str, given: &[String], members: &[Member]) -> Result<(), String> {
    let known = !members.is_empty() && !given.iter().any(|a| a.starts_with("--manifest-path"));
    if known && members.iter().all(|m| m.name != package) {
        return Err(format!("the workspace has no package named `{package}`"));
    }
    Ok(())
}

/// Start serving in a background thread.
pub fn start(options: Options) -> io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", options.port))?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(State { options, stop: stop.clone(), run: Mutex::new(None) });
    let thread = thread::spawn(move || {
        while !state.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = state.clone();
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = handle(stream, &state);
                    });
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                },
                Err(_) => break,
            }
        }
    });
    Ok(Server { addr, stop, thread: Some(thread) })
}

struct Request {
    method: String,
    path: String,
    host_allowed: bool,
    origin_allowed: bool,
    body: Vec<u8>,
}

fn read_request(reader: &mut BufReader<TcpStream>, port: u16) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    // None means the header was absent. A repeated header is always invalid.
    let mut host_allowed = None;
    let mut host = String::new();
    let mut origin = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = lower.strip_prefix("host:") {
            host_allowed = Some(host_allowed.is_none() && is_this_server(value.trim(), port));
            host = value.trim().to_string();
        } else if let Some(value) = lower.strip_prefix("origin:") {
            // The authority, or None when it is not one `http://` origin.
            let authority = value.trim().strip_prefix("http://").map(str::to_string);
            origin = Some(if origin.is_none() { authority } else { None });
        }
    }
    if content_length > 1 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body)?;
    Ok(Some(Request {
        method,
        path,
        host_allowed: host_allowed.unwrap_or(false),
        // The page itself is the origin the request is addressed to: another
        // loopback name can be another process (`localhost` may resolve to
        // `[::1]`, where another server can hold the same port).
        origin_allowed: origin.is_none_or(|authority| {
            authority.is_some_and(|a| is_this_server(&a, port) && same_authority(&a, &host))
        }),
        body,
    }))
}

fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn respond_json(stream: &mut TcpStream, status: u16, value: Value) -> io::Result<()> {
    respond(stream, status, "application/json", value.to_string().as_bytes())
}

/// Whether `authority`, from a `Host` or an `Origin`, is this server. Any
/// other name is another site, even if it resolves to 127.0.0.1.
fn is_this_server(authority: &str, port: u16) -> bool {
    // Browsers leave out the default port.
    let (host, given) = authority.rsplit_once(':').unwrap_or((authority, "80"));
    matches!(host, "127.0.0.1" | "localhost") && given == port.to_string()
}

/// Whether two authorities of this server name it alike: the same name and
/// the same port, the default one written or not.
fn same_authority(a: &str, b: &str) -> bool {
    let split = |authority: &str| {
        let (host, port) = authority.rsplit_once(':').unwrap_or((authority, "80"));
        (host.to_string(), port.to_string())
    };
    split(a) == split(b)
}

fn handle(stream: TcpStream, state: &Arc<State>) -> io::Result<()> {
    let port = stream.local_addr()?.port();
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    let Some(request) = read_request(&mut reader, port)? else {
        return Ok(());
    };
    if !request.host_allowed {
        let refusal =
            format!("only http://127.0.0.1:{port}/ and http://localhost:{port}/ are served");
        return respond(&mut stream, 403, "text/plain", refusal.as_bytes());
    }
    if request.method == "POST" && !request.origin_allowed {
        return respond(&mut stream, 403, "text/plain", b"cross-site requests are refused");
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => respond(&mut stream, 200, "text/html; charset=utf-8", INDEX.as_bytes()),
        ("GET", "/api/state") => respond_json(&mut stream, 200, snapshot(state)),
        ("GET", "/api/run") => {
            let log = state.log().as_ref().map_or(Value::Null, |log| log.json(true));
            respond_json(&mut stream, 200, log)
        },
        ("GET", "/api/events") => events(stream, state),
        ("GET", path) if path.starts_with("/grid/") => {
            let name = &path["/grid/".len()..];
            let safe = !name.is_empty()
                && !name.contains(['/', '\\'])
                && !name.contains("..")
                && name.ends_with(".html");
            match safe.then(|| fs::read(state.dir().join("coverage").join(name))) {
                Some(Ok(page)) => respond(&mut stream, 200, "text/html; charset=utf-8", &page),
                _ => respond(&mut stream, 404, "text/plain", b"no such page"),
            }
        },
        ("POST", path @ ("/api/run" | "/api/discover")) => {
            let started = if path == "/api/run" {
                run_request(state, &request.body).and_then(|(name, spec)| {
                    let members = workspace_members(&state.options.cargo);
                    let (args, notes) =
                        run_command(spec.as_ref(), &state.options.cargo_args, &members)?;
                    start_run(state, &name, args, notes, None)
                })
            } else {
                let (given, _) = split_args(&state.options.cargo_args);
                let members = workspace_members(&state.options.cargo);
                let (extra, notes) = cargo_args_for(None, given, &members);
                let mut args = vec!["test".to_string()];
                args.extend(extra);
                args.extend(["--no-run", "--message-format=json"].map(String::from));
                start_run(state, "discover tests", args, notes, Some(Box::new(finish_discovery)))
            };
            match started {
                Ok(id) => respond_json(&mut stream, 202, json!({ "id": id })),
                Err(Problem(status, message)) => {
                    respond_json(&mut stream, status, json!({ "error": message }))
                },
            }
        },
        ("POST", "/api/targets") => {
            match parse_target(&request.body) {
                Ok(target) => {
                    let path = state.dir().join("targets.jsonl");
                    fs::create_dir_all(state.dir())?;
                    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
                    writeln!(file, "{}", serde_json::to_string(&target).unwrap_or_default())?;
                    let count = load_targets(&path).map(|t| t.len()).unwrap_or(0);
                    respond_json(&mut stream, 200, json!({ "targets": count }))
                },
                Err(e) => respond(&mut stream, 400, "text/plain", e.as_bytes()),
            }
        },
        ("POST", "/api/targets/clear") => {
            fs::create_dir_all(state.dir())?;
            fs::write(state.dir().join("targets.jsonl"), "")?;
            respond_json(&mut stream, 200, json!({ "targets": 0 }))
        },
        ("GET", _) => respond(&mut stream, 404, "text/plain", b"not found"),
        _ => respond(&mut stream, 405, "text/plain", b"method not allowed"),
    }
}

fn parse_target(body: &[u8]) -> Result<CoverageTarget, String> {
    let target: CoverageTarget = serde_json::from_slice(body)
        .map_err(|e| format!("expected {{\"file\",\"begin_line\",\"end_line\"}}: {e}"))?;
    if target.file.trim().is_empty() || target.file.contains(['\n', '\r']) {
        return Err("file must be a single non-empty line".to_string());
    }
    if target.begin_line == 0 || target.begin_line > target.end_line {
        return Err("lines must satisfy 1 <= begin_line <= end_line".to_string());
    }
    Ok(target)
}

// ---- running cargo ---------------------------------------------------------

/// Why a run was not started, and the HTTP status that says so.
struct Problem(u16, String);

impl From<String> for Problem {
    fn from(message: String) -> Self {
        Problem(400, message)
    }
}

/// What a `POST /api/run` body asks for: a property by report name, an
/// explicit spec (as `tests.json` lists them), or everything (`{}`).
fn run_request(state: &State, body: &[u8]) -> Result<(String, Option<RunSpec>), Problem> {
    let value: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|e| format!("expected a JSON object: {e}"))?
    };
    if let Some(name) = value.get("name").and_then(Value::as_str) {
        let reports = latest_reports(state.dir());
        let report = reports
            .get(name)
            .ok_or_else(|| format!("no report named `{name}` in reports.jsonl"))?;
        let spec: RunSpec = serde_json::from_value(report.get("run").cloned().unwrap_or(Value::Null))
            .map_err(|_| format!("the report for `{name}` does not say how it was run; run it once under cargo with this version"))?;
        return Ok((name.to_string(), Some(spec)));
    }
    if value.get("kind").is_some() {
        let spec: RunSpec = serde_json::from_value(value.clone())
            .map_err(|e| format!("expected {{package, kind, target, test}}: {e}"))?;
        let name =
            spec.test.clone().or_else(|| spec.target.clone()).unwrap_or_else(|| "run".to_string());
        return Ok((name, Some(spec)));
    }
    Ok(("all tests".to_string(), None))
}

/// The cargo arguments `POST /api/run` starts for a spec, with `cargo_args`
/// (`--cargo-args`) and the workspace's `members`, and the notes on features
/// it dropped; or why it is refused.
fn run_command(
    spec: Option<&RunSpec>,
    cargo_args: &[String],
    members: &[Member],
) -> Result<(Vec<String>, Vec<String>), String> {
    let (given, forwarded) = split_args(cargo_args);
    let package = spec.and_then(|s| s.package.as_deref());
    let (extra, notes) = cargo_args_for(package, given, members);
    let args = run_args(spec, &extra, forwarded)?;
    if let Some(package) = package {
        check_package(package, given, members)?;
    }
    Ok((args, notes))
}

/// Split Cargo arguments from those forwarded to the test harness or example.
pub(crate) fn split_args(args: &[String]) -> (&[String], &[String]) {
    match args.iter().position(|arg| arg == "--") {
        Some(i) => (&args[..i], &args[i + 1..]),
        None => (args, &[]),
    }
}

/// The cargo arguments for a spec (`None` runs every test). Its values come
/// from a request or a report file: they are passed where neither cargo nor
/// the test harness reads flags, and one that looks like a flag is refused.
fn run_args(
    spec: Option<&RunSpec>,
    extra: &[String],
    forwarded: &[String],
) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = match spec {
        None => ["test", "--tests"].map(String::from).into(),
        Some(spec) => {
            for (what, value) in
                [("package", &spec.package), ("target", &spec.target), ("test", &spec.test)]
            {
                if let Some(value) = value
                    && (value.is_empty() || value.starts_with('-'))
                {
                    return Err(format!("`{value}` is not the name of a {what}"));
                }
            }
            let package =
                spec.package.as_deref().ok_or("the report does not say which package ran it")?;
            let package = format!("--package={package}");
            if spec.kind == "example" {
                let target =
                    spec.target.as_deref().ok_or("the report does not name the example")?;
                vec!["run".to_string(), package, format!("--example={target}")]
            } else {
                vec!["test".to_string(), package, "--tests".to_string()]
            }
        },
    };
    args.extend_from_slice(extra);
    if let Some(test) = spec.filter(|s| s.kind != "example").and_then(|s| s.test.as_deref()) {
        args.push("--".into());
        let mut harness = forwarded.iter();
        let mut exact = false;
        while let Some(arg) = harness.next() {
            if arg == "--" {
                break;
            }
            exact |= arg == "--exact";
            args.push(arg.clone());
            // A skip filter or log path can itself be `--` or `--exact`.
            if matches!(arg.as_str(), "--skip" | "--logfile") {
                let value = harness.next().ok_or_else(|| format!("{arg} needs a value"))?;
                args.push(value.clone());
            }
        }
        if !exact {
            args.push("--exact".into());
        }
        args.push("--".into());
        args.extend(harness.cloned());
        args.push(test.to_string());
    } else if !forwarded.is_empty() {
        args.push("--".into());
        args.extend_from_slice(forwarded);
    }
    Ok(args)
}

/// `path`, resolved against `base` when relative.
pub(crate) fn absolute(path: &Path, base: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { base.join(path) }
}

/// The environment every run gets, as `(name, value)` for the log. Saved
/// failures are part of the project, not artifacts of a run, so they stay
/// where `cargo test` keeps them. `say` reports Cargo lock waits and warnings.
pub(crate) fn run_env(options: &Options, say: &dyn Fn(String)) -> Vec<(String, String)> {
    // An unknown working directory leaves the paths relative, as given.
    let cwd = std::env::current_dir().unwrap_or_default();
    let dir = absolute(&options.dir, &cwd);
    let mut env = vec![
        ("EPHYRA_COVERAGE_HTML".to_string(), dir.join("coverage").display().to_string()),
        ("EPHYRA_COVERAGE_TARGETS".to_string(), dir.join("targets.jsonl").display().to_string()),
        ("EPHYRA_OBSERVATIONS".to_string(), dir.join("observations").display().to_string()),
        ("EPHYRA_REPORT_JSON".to_string(), dir.join("reports.jsonl").display().to_string()),
        ("RUST_TEST_THREADS".to_string(), "1".to_string()),
        ("CARGO_TERM_COLOR".to_string(), "never".to_string()),
    ];
    if options.instrument {
        env.push(("EPHYRA_PROFRAW_DIR".to_string(), dir.join("profraw").display().to_string()));
    }
    env.push((
        "CARGO_TARGET_DIR".to_string(),
        absolute(&options.resolved_target_dir(), &cwd).display().to_string(),
    ));
    env.extend(options.environment.iter().cloned());
    if (options.instrument || !options.rustflags.is_empty())
        && let Some(variable) = instrumented_rustflags(options, &dir, say)
    {
        env.retain(|(name, _)| *name != variable.0);
        env.push(variable);
    }
    env
}

/// Preserve Cargo's flag precedence when adding instrumentation and the
/// flags of [`Options::rustflags`].
fn instrumented_rustflags(
    options: &Options,
    dir: &Path,
    say: &dyn Fn(String),
) -> Option<(String, String)> {
    let exported = |name: &str| {
        let given = options.environment.iter().rev().find(|(given, _)| given == name);
        given.map(|(_, value)| value.clone()).or_else(|| std::env::var(name).ok())
    };
    let encoded = exported("CARGO_ENCODED_RUSTFLAGS");
    let flags = match (&encoded, exported("RUSTFLAGS")) {
        (Some(flags), _) => Some(decoded(flags)),
        (None, Some(flags)) => {
            let flags = flags.split(' ').map(str::trim).filter(|flag| !flag.is_empty());
            Some(flags.map(String::from).collect())
        },
        (None, None) => configured_rustflags(options, dir, say),
    };
    let Some(mut flags) = flags else {
        // Setting either variable here would hide configured flags and could skip tests.
        let added = match (options.instrument, options.rustflags.is_empty()) {
            (true, true) => "coverage instrumentation",
            (true, false) => "coverage instrumentation or the flags of --rustflags",
            (false, _) => "the flags of --rustflags",
        };
        say(format!(
            "warning: could not resolve Cargo's rustflags. Running without adding {added}."
        ));
        return None;
    };
    flags.extend(options.rustflags.iter().cloned());
    // The last setting wins, even if an earlier flag disabled coverage.
    let coverage = ["-C", "instrument-coverage"].map(String::from);
    if options.instrument && !flags.ends_with(&coverage) {
        flags.extend(coverage);
    }
    // Cargo splits `RUSTFLAGS` at spaces and ignores it if the encoded variable is set.
    let spaced = |flag: &String| flag.is_empty() || flag.contains(char::is_whitespace);
    if encoded.is_some() || flags.iter().any(spaced) {
        Some(("CARGO_ENCODED_RUSTFLAGS".to_string(), flags.join("\x1f")))
    } else {
        Some(("RUSTFLAGS".to_string(), flags.join(" ")))
    }
}

/// The flags in a `CARGO_ENCODED_RUSTFLAGS` value.
fn decoded(flags: &str) -> Vec<String> {
    if flags.is_empty() {
        return Vec::new();
    }
    flags.split('\x1f').map(String::from).collect()
}

/// Cargo supplies the resolved flags to build scripts. Hex encoding preserves
/// whitespace and separators in the line-based build script output.
const PROBE: [(&str, &str); 4] = [
    (
        "Cargo.toml",
        "[package]\nname = \"ephyra-rustflags\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"lib.rs\"\n\n[workspace]\n",
    ),
    (
        "build.rs",
        r#"//! Written by `ephyra`, to see which rustc flags cargo uses.

fn main() {
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    print!("cargo::rustc-env=EPHYRA_RUSTFLAGS=");
    for byte in std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap().bytes() {
        print!("{byte:02x}");
    }
    println!();
}
"#,
    ),
    ("lib.rs", "//! Empty: a package needs a target.\n"),
    (".gitignore", "*\n"),
];

/// Ask Cargo to resolve the configuration for the requested targets.
/// One environment variable can only represent flags shared by all targets.
fn configured_rustflags(
    options: &Options,
    dir: &Path,
    say: &dyn Fn(String),
) -> Option<Vec<String>> {
    // Let Cargo create the target directory so it can mark it as a cache.
    let probe = dir.join("rustflags");
    if !probe.exists() {
        // Publish the complete package at once if other runs share this directory.
        fs::create_dir_all(dir).ok()?;
        let pending = dir.join(format!("rustflags.{}", std::process::id()));
        fs::create_dir(&pending).ok()?;
        let installed = PROBE
            .iter()
            .try_for_each(|(name, text)| fs::write(pending.join(name), text))
            .and_then(|()| fs::rename(&pending, &probe));
        if installed.is_err() {
            let _ = fs::remove_dir_all(&pending);
        }
    }
    for (name, text) in PROBE {
        let path = probe.join(name);
        if !fs::read_to_string(&path).is_ok_and(|written| written == text) {
            say(format!(
                "  cannot reuse {}. Choose another artifact directory with --dir.",
                path.display()
            ));
            return None;
        }
    }
    // Cargo reads configuration from the working directory. Keep the probe's
    // lockfile separate from the project's, and its compiled build script in
    // the run's target directory. The artifact directory may come from elsewhere.
    let target_dir = options.resolved_target_dir();
    let own = |key: &str, path: &Path| {
        Some(["--config".to_string(), format!("{key}={}", Value::from(path.to_str()?))])
    };
    let mut cargo = Command::new(&options.cargo)
        .args(["check", "--message-format=json", "--manifest-path"])
        .arg(probe.join("Cargo.toml"))
        .args(configuration_args(&options.cargo_args))
        .args(own("resolver.lockfile-path", &options.dir.join("rustflags/Cargo.lock"))?)
        .args(own("build.build-dir", &target_dir)?)
        .envs(options.environment.iter().cloned())
        .env("CARGO_TARGET_DIR", &target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = cargo.stdout.take()?;
    let messages = thread::spawn(move || io::read_to_string(stdout));
    for line in BufReader::new(cargo.stderr.take()?).lines().map_while(Result::ok) {
        if line.contains("waiting for file lock") {
            say(line);
        }
    }
    let status = cargo.wait().ok()?;
    let messages = messages.join().ok()?.ok()?;
    if !status.success() {
        return None;
    }
    let mut flags = messages
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        // Cargo can build the standard library too, and run its build scripts.
        .filter(|message| message["env"][0][0] == "EPHYRA_RUSTFLAGS")
        .map(|message| message["env"][0][1].as_str().and_then(from_hex));
    let first = flags.next()??;
    flags.all(|other| other.as_ref() == Some(&first)).then(|| decoded(&first))
}

fn from_hex(text: &str) -> Option<String> {
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Forward target and configuration options and honor network restrictions.
fn configuration_args(args: &[String]) -> Vec<String> {
    let (args, _) = split_args(args);
    let mut selected = Vec::new();
    // Even a frozen project build may need to create the probe's own lockfile.
    if args.iter().any(|arg| arg == "--offline" || arg == "--frozen") {
        selected.push("--offline".to_string());
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--target" || arg == "--config" {
            selected.push(arg.clone());
            selected.extend(args.next().cloned());
        } else if arg.starts_with("--target=") || arg.starts_with("--config=") {
            selected.push(arg.clone());
        }
    }
    selected
}

/// Run `cargo test` in the foreground with reports, observations, coverage
/// pages and targets routed through [`Options::dir`]. Extra cargo and
/// test-harness arguments come from [`Options::cargo_args`].
///
/// This is the non-HTTP half of the local workflow used by the `ephyra
/// test` command. The child inherits stdin, stdout and stderr.
pub fn run_tests(options: &Options) -> io::Result<std::process::ExitStatus> {
    fs::create_dir_all(&options.dir)?;
    Command::new(&options.cargo)
        .arg("test")
        .args(&options.cargo_args)
        .envs(run_env(options, &|line| println!("{line}")))
        .status()
}

type StdoutHandler = Box<dyn FnOnce(&Arc<State>, u64, String) + Send>;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn push_line(state: &State, id: u64, line: String) {
    if let Some(log) = state.log().as_mut()
        && log.id == id
    {
        log.push(line);
    }
}

/// Start `cargo <args>` in the background, one run at a time. Its stderr
/// streams into the log; so does stdout, unless `on_stdout` wants it whole
/// when the process ends.
fn start_run(
    state: &Arc<State>,
    name: &str,
    args: Vec<String>,
    notes: Vec<String>,
    on_stdout: Option<StdoutHandler>,
) -> Result<u64, Problem> {
    let mut slot = state.log();
    if let Some(log) = slot.as_ref()
        && log.running()
    {
        return Err(Problem(409, format!("`{}` is still running", log.name)));
    }
    fs::create_dir_all(state.dir())
        .map_err(|e| Problem(500, format!("could not create {}: {e}", state.dir().display())))?;
    let id = slot.as_ref().map_or(1, |log| log.id + 1);
    let display = command_line(&state.options.cargo, &args);
    let mut log = RunLog {
        id,
        name: name.to_string(),
        command: display.clone(),
        started: now(),
        finished: None,
        status: None,
        lines: Vec::new(),
        dropped: 0,
    };
    log.push(format!("$ {display}"));
    for note in notes {
        log.push(note);
    }
    *slot = Some(log);
    drop(slot);

    // Cargo can keep this waiting: the run is in the log by now.
    let env = run_env(&state.options, &|line| push_line(state, id, line));
    let with = env
        .iter()
        // Encoded rustflags have a separator that does not show.
        .map(|(k, v)| format!("{k}={}", shell_quote(&v.replace('\x1f', "\\x1f"))))
        .collect::<Vec<_>>()
        .join(" ");
    push_line(state, id, format!("  with {with}"));
    let mut child = Command::new(&state.options.cargo)
        .args(&args)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let error = format!("could not start `{display}`: {e}");
            finish_run(state, id, None, error.clone());
            error
        })?;

    let err_thread = pump(state, id, child.stderr.take(), false);
    let out_thread = pump(state, id, child.stdout.take(), on_stdout.is_some());
    let state = state.clone();
    thread::spawn(move || {
        let _ = err_thread.join();
        let collected = out_thread.join().unwrap_or_default();
        let status = child.wait().ok().and_then(|s| s.code());
        if let Some(handler) = on_stdout {
            handler(&state, id, collected);
        }
        let line = match status {
            Some(0) => "finished: ok".to_string(),
            Some(code) => format!("finished: exit code {code}"),
            None => "finished: stopped by a signal".to_string(),
        };
        finish_run(&state, id, status, line);
    });
    Ok(id)
}

/// Close run `id`'s log with a last line.
fn finish_run(state: &State, id: u64, status: Option<i32>, line: String) {
    if let Some(log) = state.log().as_mut()
        && log.id == id
    {
        log.push(line);
        log.status = status;
        log.finished = Some(now());
    }
}

/// Stream `pipe` into run `id`'s log line by line, or, with `collect`, into
/// the string the thread returns.
fn pump(
    state: &Arc<State>,
    id: u64,
    pipe: Option<impl Read + Send + 'static>,
    collect: bool,
) -> JoinHandle<String> {
    let state = state.clone();
    thread::spawn(move || {
        let mut collected = String::new();
        if let Some(pipe) = pipe {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if collect {
                    collected.push_str(&line);
                    collected.push('\n');
                } else {
                    push_line(&state, id, line);
                }
            }
        }
        collected
    })
}

/// `cargo` and `args` as one shell command line, quoted where needed.
pub fn command_line(cargo: &Path, args: &[String]) -> String {
    format!(
        "{} {}",
        cargo.display(),
        args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
    )
}

fn shell_quote(arg: &str) -> String {
    if arg.is_empty() || arg.contains([' ', '"', '\'', '$', '&', '|', ';', '<', '>', '(', ')']) {
        format!("'{}'", arg.replace('\'', "'\\''"))
    } else {
        arg.to_string()
    }
}

// ---- discovering tests -----------------------------------------------------

/// A test or example binary cargo built.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Artifact {
    pub package: String,
    pub kind: String,
    pub name: String,
    pub executable: PathBuf,
    /// Built with the test harness (`profile.test`).
    pub test: bool,
}

/// The binaries and the directories of their Rust dylibs from one Cargo build.
pub(crate) fn parse_artifacts(stdout: &str) -> (Vec<Artifact>, Vec<PathBuf>) {
    let mut dylib_dirs = Vec::new();
    let binaries = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| value.get("reason").and_then(Value::as_str) == Some("compiler-artifact"))
        .filter_map(|value| {
            let target = value.get("target")?;
            let kinds = target.get("kind")?.as_array()?;
            let Some(executable) = value.get("executable")?.as_str() else {
                if kinds.iter().any(|kind| kind == "dylib") {
                    let files = value.get("filenames")?.as_array()?;
                    for file in files.iter().filter_map(Value::as_str) {
                        if let Some(dir) = Path::new(file).parent() {
                            dylib_dirs.push(dir.to_path_buf());
                        }
                    }
                }
                return None;
            };
            let kind = kinds.first()?.as_str()?.to_string();
            let name = target.get("name")?.as_str()?.to_string();
            let test = value.get("profile").and_then(|p| p.get("test")).and_then(Value::as_bool);
            let package = package_name(value.get("package_id")?.as_str()?);
            Some(Artifact {
                package,
                kind,
                name,
                executable: PathBuf::from(executable),
                test: test.unwrap_or(false),
            })
        })
        .collect();
    dylib_dirs.sort();
    dylib_dirs.dedup();
    (binaries, dylib_dirs)
}

/// The package name in a cargo package id: `path+file:///…/name#0.1.0`, or
/// `…#name@0.1.0` when the name is not the last path segment.
fn package_name(id: &str) -> String {
    let (base, fragment) = id.rsplit_once('#').unwrap_or((id, ""));
    match fragment.split_once('@') {
        Some((name, _)) => name.to_string(),
        None => base.trim_end_matches('/').rsplit('/').next().unwrap_or(base).to_string(),
    }
}

/// A command that runs a built test binary outside cargo. Proc macro tests link
/// the standard library dynamically, and a dependency can be a `dylib`, so the
/// loader needs a library search path, as `cargo test` sets one.
pub(crate) fn test_binary(executable: &Path, dylib_dirs: &[PathBuf]) -> Command {
    let variable = if cfg!(windows) {
        "PATH"
    } else if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    // Cargo can place dylibs and test binaries in separate target and build directories.
    let mut paths = dylib_dirs.to_vec();
    if let Some(dir) = executable.parent() {
        paths.push(dir.to_path_buf());
        // Build scripts can put shared libraries in the profile directory.
        // Tests live in <profile>/deps or, since Cargo 1.100, <profile>/build/<pkg>/<hash>/out.
        let profile = if dir.ends_with("out") {
            dir.ancestors().nth(3).filter(|p| p.ends_with("build")).and_then(Path::parent)
        } else {
            dir.parent()
        };
        paths.extend(profile.map(Path::to_path_buf));
    }
    paths.extend(rustc_libdir());
    match std::env::var_os(variable) {
        Some(inherited) => paths.extend(std::env::split_paths(&inherited)),
        // What the loader searches while the variable is not set.
        None if cfg!(target_os = "macos") => {
            paths.extend(std::env::var_os("HOME").map(|home| Path::new(&home).join("lib")));
            paths.extend(["/usr/local/lib", "/usr/lib"].map(PathBuf::from));
        },
        None => {},
    }
    let mut command = Command::new(executable);
    if let Ok(paths) = std::env::join_paths(paths) {
        command.env(variable, paths);
    }
    command
}

/// Where rustc keeps the shared standard library, asked once.
fn rustc_libdir() -> Option<PathBuf> {
    static LIBDIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    let ask = || {
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or("rustc".into()))
            .args(["--print", "target-libdir"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        Some(PathBuf::from(String::from_utf8(output.stdout).ok()?.trim()))
    };
    LIBDIR.get_or_init(ask).clone()
}

/// The tests a test binary lists (`--list --format terse`).
pub(crate) fn list_tests(executable: &Path, dylib_dirs: &[PathBuf]) -> io::Result<Vec<String>> {
    let output = test_binary(executable, dylib_dirs)
        .args(["--list", "--format", "terse"])
        .env("RUST_TEST_THREADS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    Ok(parse_test_list(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_test_list(stdout: &str) -> Vec<String> {
    stdout.lines().filter_map(|line| line.strip_suffix(": test")).map(str::to_string).collect()
}

/// After `cargo test --no-run --message-format=json`: list every test binary's
/// tests and every example into `tests.json`.
fn finish_discovery(state: &Arc<State>, id: u64, stdout: String) {
    let mut entries = Vec::new();
    let mut total = 0usize;
    let (artifacts, dylib_dirs) = parse_artifacts(&stdout);
    for artifact in artifacts {
        let (kind, tests) = if artifact.test {
            let tests = list_tests(&artifact.executable, &dylib_dirs).unwrap_or_default();
            if tests.is_empty() {
                continue;
            }
            push_line(
                state,
                id,
                format!("{} ({}): {} tests", artifact.name, artifact.kind, tests.len()),
            );
            total += tests.len();
            ("test", tests)
        } else if artifact.kind == "example" {
            push_line(state, id, format!("{} (example)", artifact.name));
            ("example", Vec::new())
        } else {
            continue;
        };
        entries.push(json!({
            "package": artifact.package,
            "kind": kind,
            "target": artifact.name,
            "tests": tests,
        }));
    }
    let path = state.dir().join("tests.json");
    match fs::create_dir_all(state.dir())
        .and_then(|_| fs::write(&path, serde_json::to_string_pretty(&entries).unwrap_or_default()))
    {
        Ok(()) => {
            push_line(
                state,
                id,
                format!(
                    "{total} tests in {} binaries written to {}",
                    entries.len(),
                    path.display()
                ),
            )
        },
        Err(e) => push_line(state, id, format!("could not write {}: {e}", path.display())),
    }
}

fn discovered_tests(dir: &Path) -> Value {
    fs::read_to_string(dir.join("tests.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!([]))
}

// ---- files and events ------------------------------------------------------

/// Server-sent events: one line naming what changed (`pages`, `targets`,
/// `reports`, `tests`, `run`) whenever it does, with keepalives.
fn events(mut stream: TcpStream, state: &State) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
    )?;
    stream.write_all(b": connected\n\n")?;
    stream.flush()?;
    let mut last = fingerprints(state);
    let mut ticks = 0u32;
    while !state.stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(300));
        let now = fingerprints(state);
        for (what, digest) in &now {
            if last.get(what) != Some(digest) {
                stream.write_all(format!("data: {what}\n\n").as_bytes())?;
                stream.flush()?;
            }
        }
        last = now;
        ticks += 1;
        if ticks.is_multiple_of(50) {
            stream.write_all(b": keepalive\n\n")?;
            stream.flush()?;
        }
    }
    Ok(())
}

/// A digest per watched group: `pages` (coverage/*.html), `targets`,
/// `reports`, `tests` (tests.json) and `run` (the log).
fn fingerprints(state: &State) -> BTreeMap<&'static str, u64> {
    fn stamp(hasher: &mut DefaultHasher, path: &Path) {
        if let Ok(meta) = fs::metadata(path) {
            path.hash(hasher);
            meta.len().hash(hasher);
            if let Ok(modified) = meta.modified() {
                modified.hash(hasher);
            }
        }
    }
    let dir = state.dir();
    let mut out = BTreeMap::new();
    let mut pages = DefaultHasher::new();
    for page in grid_pages(dir) {
        stamp(&mut pages, &page.path);
    }
    out.insert("pages", pages.finish());
    for (what, file) in
        [("targets", "targets.jsonl"), ("reports", "reports.jsonl"), ("tests", "tests.json")]
    {
        let mut hasher = DefaultHasher::new();
        stamp(&mut hasher, &dir.join(file));
        out.insert(what, hasher.finish());
    }
    let mut run = DefaultHasher::new();
    if let Some(log) = state.log().as_ref() {
        (log.id, log.lines.len(), log.dropped, log.finished).hash(&mut run);
    }
    out.insert("run", run.finish());
    out
}

struct Page {
    name: String,
    path: PathBuf,
    modified: u64,
}

fn grid_pages(dir: &Path) -> Vec<Page> {
    let mut pages: Vec<Page> = fs::read_dir(dir.join("coverage"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    let name = path.file_name()?.to_str()?.strip_suffix(".html")?.to_string();
                    let modified = entry
                        .metadata()
                        .ok()?
                        .modified()
                        .ok()?
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_secs();
                    Some(Page { name, path, modified })
                })
                .collect()
        })
        .unwrap_or_default();
    pages.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
    pages
}

/// The latest report per property from `reports.jsonl`.
fn latest_reports(dir: &Path) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Ok(text) = fs::read_to_string(dir.join("reports.jsonl")) else {
        return out;
    };
    for line in text.lines() {
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && let Some(name) = value.get("name").and_then(Value::as_str)
        {
            out.insert(name.to_string(), value);
        }
    }
    out
}

/// Everything the pages need, as JSON.
fn snapshot(state: &State) -> Value {
    let dir = state.dir();
    let reports = latest_reports(dir);
    // A page is named after a file-safe stem of the property's name
    // (`planted::bst` writes `planted_bst.html`), which its report records.
    let by_page: BTreeMap<&str, &Value> = reports
        .values()
        .filter_map(|report| {
            let page = Path::new(report.get("coverage_html")?.as_str()?);
            Some((page.file_stem()?.to_str()?, report))
        })
        .collect();
    let pages: Vec<Value> = grid_pages(dir)
        .iter()
        .map(|page| {
            json!({
                "name": page.name,
                "page": format!("/grid/{}.html", page.name),
                "modified": page.modified,
                "report": by_page.get(page.name.as_str()),
            })
        })
        .collect();
    let targets = load_targets(&dir.join("targets.jsonl")).unwrap_or_default();
    let run = state.log().as_ref().map(|log| log.json(false));
    json!({
        "dir": dir.display().to_string(),
        "pages": pages,
        "targets": targets,
        "reports": reports,
        "tests": discovered_tests(dir),
        "run": run,
        "cargo_args": state.options.cargo_args,
        "instrument": state.options.instrument,
    })
}

/// The index page: a shell that renders `/api/state` and `/api/run`.
const INDEX: &str = include_str!("serve.html");

#[cfg(test)]
mod tests {
    use super::*;

    /// Supply the server's address if an HTTP/1.1 fixture omits `Host`.
    fn reply(addr: SocketAddr, raw: &str) -> (String, String) {
        let raw = if raw.to_ascii_lowercase().contains("\r\nhost:") {
            raw.to_string()
        } else {
            raw.replacen(" HTTP/1.1\r\n", &format!(" HTTP/1.1\r\nHost: {addr}\r\n"), 1)
        };
        exchange(addr, &raw)
    }

    /// Send `raw` as it is; the reply's headers and body.
    fn exchange(addr: SocketAddr, raw: &str) -> (String, String) {
        receive(send(addr, raw), raw)
    }

    fn send(addr: SocketAddr, raw: &str) -> TcpStream {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream
    }

    /// The reply to `raw` on `stream`: its headers and body.
    fn receive(stream: TcpStream, raw: &str) -> (String, String) {
        try_receive(stream, raw).unwrap_or_else(|e| panic!("{raw:?}: {e}"))
    }

    fn try_receive(stream: TcpStream, raw: &str) -> io::Result<(String, String)> {
        // A complete reply ends after Content-Length bytes, even if the socket
        // closes with a reset instead of EOF.
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            let n = reader.read_line(&mut headers)?;
            assert_ne!(n, 0, "incomplete headers for {raw:?}");
        }
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .expect("expected a finite response")
            .parse()
            .unwrap();
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        Ok((headers, String::from_utf8(body).unwrap()))
    }

    fn request(addr: SocketAddr, raw: &str) -> (u16, String) {
        let (headers, body) = reply(addr, raw);
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body)
    }

    fn post(addr: SocketAddr, path: &str, body: &str, extra_headers: &str) -> (u16, String) {
        request(
            addr,
            &format!(
                "POST {path} HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
                body.len()
            ),
        )
    }

    /// Poll `/api/run` until the run has finished; its log.
    #[cfg(unix)]
    fn wait_idle(addr: SocketAddr) -> Value {
        let mut log = Value::Null;
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(100));
            log = serde_json::from_str(&request(addr, "GET /api/run HTTP/1.1\r\n\r\n").1).unwrap();
            if log["running"] == false {
                break;
            }
        }
        assert_eq!(log["running"], false, "{log}");
        log
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ephyra-serve-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("coverage")).unwrap();
        dir
    }

    #[test]
    fn serves_pages_state_targets_and_events() {
        let dir = temp_dir("pages");
        let page = |stem: &str| dir.join("coverage").join(format!("{stem}.html"));
        fs::write(page("demo"), "<html>demo page</html>").unwrap();
        // The library names pages by a file-safe stem of the property name.
        fs::write(page("planted_bst"), "<html>bst page</html>").unwrap();
        let reports = [
            json!({
                "name": "demo",
                "status": "Passed",
                "tests": 5,
                "unique_tests": 4,
                "health": [],
                "coverage": { "functions_reached": 1, "functions_total": 2 },
                "coverage_html": page("demo"),
            }),
            json!({ "name": "planted::bst", "status": "Failed", "coverage_html": page("planted_bst") }),
        ];
        fs::write(dir.join("reports.jsonl"), reports.map(|r| format!("{r}\n")).concat()).unwrap();
        let server = start(Options { dir: dir.clone(), port: 0, ..Options::default() }).unwrap();
        let addr = server.addr();

        let (status, body) = request(addr, "GET / HTTP/1.1\r\n\r\n");
        assert_eq!(status, 200);
        assert!(body.contains("/api/state"), "{body}");

        let (status, body) = request(addr, "GET /grid/demo.html HTTP/1.1\r\n\r\n");
        assert_eq!((status, body.as_str()), (200, "<html>demo page</html>"));
        assert_eq!(request(addr, "GET /grid/../Cargo.toml HTTP/1.1\r\n\r\n").0, 404);
        assert_eq!(request(addr, "GET /grid/nope.html HTTP/1.1\r\n\r\n").0, 404);
        assert_eq!(request(addr, "GET /nowhere HTTP/1.1\r\n\r\n").0, 404);
        assert_eq!(request(addr, "DELETE / HTTP/1.1\r\n\r\n").0, 405);

        let body = "{\"file\":\"src/lib.rs\",\"begin_line\":3,\"end_line\":4}";
        let (status, reply) = post(addr, "/api/targets", body, "");
        assert_eq!((status, reply.as_str()), (200, "{\"targets\":1}"));
        assert_eq!(
            load_targets(&dir.join("targets.jsonl")).unwrap(),
            vec![CoverageTarget::new("src/lib.rs", 3..=4)]
        );
        let bad = "{\"file\":\"\",\"begin_line\":9,\"end_line\":4}";
        assert_eq!(post(addr, "/api/targets", bad, "").0, 400);
        assert_eq!(
            post(addr, "/api/targets", body, "Origin: https://evil.example\r\n").0,
            403,
            "cross-site POSTs are refused"
        );
        assert_eq!(post(addr, "/api/targets", body, &format!("Origin: http://{addr}\r\n")).0, 200);

        let (_, state) = request(addr, "GET /api/state HTTP/1.1\r\n\r\n");
        let state: Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["dir"], dir.display().to_string());
        assert_eq!(state["targets"][0]["file"], "src/lib.rs");
        let page_report = |name: &str| {
            let pages = state["pages"].as_array().unwrap();
            pages.iter().find(|p| p["name"] == name).unwrap()["report"].clone()
        };
        assert_eq!(page_report("demo")["tests"], 5);
        assert_eq!(page_report("planted_bst")["name"], "planted::bst");
        assert_eq!(state["reports"]["demo"]["coverage"]["functions_total"], 2);
        assert_eq!(state["tests"], json!([]));
        assert_eq!(state["run"], Value::Null);
        assert_eq!(request(addr, "POST /api/targets/clear HTTP/1.1\r\n\r\n").0, 200);
        assert_eq!(fs::read_to_string(dir.join("targets.jsonl")).unwrap(), "");

        // Events: connect, change a page, expect a `pages` event.
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "GET /api/events HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        thread::sleep(Duration::from_millis(400));
        fs::write(dir.join("coverage/other.html"), "<html>other</html>").unwrap();
        let mut saw = String::new();
        for _ in 0..40 {
            line.clear();
            if reader.read_line(&mut line).is_err() {
                break;
            }
            if line.starts_with("data:") {
                saw = line.trim().to_string();
                break;
            }
        }
        assert_eq!(saw, "data: pages");
        drop(reader);
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    /// A DNS-rebinding page reaches the server under its own name: it gets no page, no run
    /// log and no state, and cannot change any.
    #[test]
    fn a_rebound_name_gets_nothing() {
        let dir = temp_dir("rebound");
        fs::write(dir.join("coverage/demo.html"), "<html>demo page</html>").unwrap();
        let server = start(Options { dir: dir.clone(), port: 0, ..Options::default() }).unwrap();
        let addr = server.addr();
        let port = addr.port();
        for path in ["/", "/grid/demo.html", "/api/run", "/api/state", "/api/events"] {
            let get =
                |host: &str| request(addr, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"));
            assert_eq!(get(&format!("evil.example:{port}")).0, 403, "{path}");
            assert_eq!(request(addr, &format!("GET {path} HTTP/1.0\r\n\r\n")).0, 403, "{path}");
        }
        let body = "{\"file\":\"src/lib.rs\",\"begin_line\":3,\"end_line\":4}";
        let rebound =
            format!("Host: evil.example:{port}\r\nOrigin: http://evil.example:{port}\r\n");
        assert_eq!(post(addr, "/api/targets", body, &rebound).0, 403);
        assert!(!dir.join("targets.jsonl").exists());
        for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
            let (status, page) =
                request(addr, &format!("GET /grid/demo.html HTTP/1.1\r\nHost: {host}\r\n\r\n"));
            assert_eq!((status, page.as_str()), (200, "<html>demo page</html>"), "{host}");
        }
        // `[::1]` is not where this server listens: another process can hold the port there.
        let v6 = format!("GET /grid/demo.html HTTP/1.1\r\nHost: [::1]:{port}\r\n\r\n");
        assert_eq!(request(addr, &v6).0, 403);
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Another server on localhost is another origin: its page cannot start runs or write
    /// targets, whichever local name it uses.
    #[test]
    fn another_local_port_cannot_post() {
        let dir = temp_dir("other-port");
        // A run that gets through must not start a real cargo.
        let cargo = dir.join("no-such-cargo");
        let server =
            start(Options { dir: dir.clone(), port: 0, cargo, ..Options::default() }).unwrap();
        let addr = server.addr();
        let port = addr.port();
        let other = port.wrapping_add(1);
        let host = format!("Host: 127.0.0.1:{port}\r\n");
        let body = "{\"file\":\"src/lib.rs\",\"begin_line\":3,\"end_line\":4}";
        for origin in [
            format!("http://127.0.0.1:{other}"),
            format!("http://localhost:{other}"),
            "http://localhost".to_string(),
            format!("http://localhost:{port}"),
            format!("http://[::1]:{port}"),
            format!("https://127.0.0.1:{port}"),
            "null".to_string(),
        ] {
            let headers = format!("{host}Origin: {origin}\r\n");
            for path in ["/api/targets", "/api/targets/clear", "/api/run", "/api/discover"] {
                assert_eq!(post(addr, path, body, &headers).0, 403, "{origin} {path}");
            }
        }
        // Two origins, even both right, are not one page.
        let own = format!("Origin: http://127.0.0.1:{port}\r\n");
        assert_eq!(post(addr, "/api/targets", body, &format!("{host}{own}{own}")).0, 403);
        assert!(!dir.join("targets.jsonl").exists());
        assert_eq!(request(addr, &format!("GET /api/run HTTP/1.1\r\n{host}\r\n")).1, "null");
        assert_eq!(post(addr, "/api/targets", body, &format!("{host}{own}")).0, 200);
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_default_http_port_can_be_omitted() {
        for host in ["127.0.0.1", "localhost"] {
            assert!(is_this_server(host, 80));
            assert!(!is_this_server(host, 7878));
        }
    }

    #[test]
    fn only_requests_for_its_own_address_are_answered() {
        let dir = temp_dir("host");
        fs::write(dir.join("coverage/demo.html"), "<html>demo page</html>").unwrap();
        let server = start(Options { dir: dir.clone(), port: 0, ..Options::default() }).unwrap();
        let addr = server.addr();
        let (port, other_port) = (addr.port(), addr.port() ^ 1);
        let status = |method: &str, path: &str, headers: &str| {
            request(addr, &format!("{method} {path} HTTP/1.1\r\n{headers}\r\n")).0
        };

        for host in [format!("127.0.0.1:{port}"), format!("LocalHost:{port}")] {
            assert_eq!(status("GET", "/", &format!("host: {host}\r\n")), 200, "{host}");
        }
        for host in [
            format!("127.0.0.1.other.example:{port}"),
            format!("127.0.0.1:{other_port}"),
            "localhost".to_string(),
            String::new(),
        ] {
            assert_eq!(status("GET", "/", &format!("Host: {host}\r\n")), 403, "{host}");
        }
        assert_eq!(request(addr, "GET / HTTP/1.0\r\n\r\n").0, 403, "no host");
        let hosts = format!("Host: localhost:{port}\r\nhost: {addr}\r\n");
        assert_eq!(status("GET", "/", &hosts), 403, "duplicate Host");

        let foreign = format!("Host: other.example:{port}\r\n");
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/api/state"),
            ("GET", "/api/run"),
            ("GET", "/api/events"),
            ("GET", "/grid/demo.html"),
            ("GET", "/nowhere"),
            ("POST", "/api/targets/clear"),
            ("DELETE", "/"),
        ] {
            assert_eq!(status(method, path, &foreign), 403, "{method} {path}");
        }

        for (origin, expected) in [
            (format!("http://127.0.0.1:{port}"), 200),
            // The other name of this server is another origin.
            (format!("http://localhost:{port}"), 403),
            (format!("http://localhost:{other_port}"), 403),
            (format!("http://localhost:{port}.other.example"), 403),
            (format!("https://localhost:{port}"), 403),
            ("http://localhost".to_string(), 403),
            ("null".to_string(), 403),
        ] {
            let status = status("POST", "/api/targets/clear", &format!("Origin: {origin}\r\n"));
            assert_eq!(status, expected, "{origin}");
        }
        let origins = format!("Origin: http://{addr}\r\norigin: http://{addr}\r\n");
        assert_eq!(status("POST", "/api/targets/clear", &origins), 403, "duplicate Origin");
        let named = format!("Host: LocalHost:{port}\r\nOrigin: http://localhost:{port}\r\n");
        assert_eq!(status("POST", "/api/targets/clear", &named), 200, "its own name");
        let (headers, _) = reply(addr, "GET / HTTP/1.1\r\n\r\n");
        assert!(headers.contains("\r\nX-Frame-Options: DENY\r\n"), "{headers}");
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    /// One authority for a `Host` or an `Origin`: this server's, or one that
    /// differs from it in one way. And whether it is this server's.
    fn draw_authority(g: &mut ephyra::Source, port: u16) -> (String, bool) {
        let ours = *g.pick(&["127.0.0.1", "localhost", "LocalHost"]);
        let other = *g.pick(&[
            "127.0.0.2",
            "0.0.0.0",
            "[::1]",
            "127.0.0.1.other.example",
            "localhost.other.example",
            "other.example",
            "",
        ]);
        match g.int(0u8..7) {
            0 => (format!("{ours}:{}", port ^ 1), false),
            1 => (ours.to_string(), false),
            2 => (format!("{ours}:{port}.other.example"), false),
            3 => (format!("{other}:{port}"), false),
            _ => (format!("{ours}:{port}"), true),
        }
    }

    /// A request for `port` with drawn `Host` and `Origin` headers; whether it
    /// is for this server, and the status it gets if it is.
    fn draw_request(g: &mut ephyra::Source, port: u16) -> (String, bool, &'static str, u16) {
        // A request whatever its headers, and its status when it is answered.
        let requests = [
            (2, ("GET", "/", "", 200)),
            (1, ("GET", "/api/state", "", 200)),
            (1, ("GET", "/api/run", "", 200)),
            (1, ("GET", "/grid/demo.html", "", 200)),
            (1, ("GET", "/nowhere", "", 404)),
            (4, ("POST", "/api/targets/clear", "", 200)),
            (4, ("POST", "/api/targets", "not a target", 400)),
            (1, ("DELETE", "/", "", 405)),
        ];
        let &(method, path, body, status) = g.weighted(&requests);
        let mut lines = vec![format!("Content-Length: {}\r\n", body.len())];
        let mut hosts = Vec::new();
        for _ in 0..*g.weighted(&[(1, 0), (8, 1), (2, 2)]) {
            let (authority, ours) = if g.bool() {
                (format!("{}:{port}", g.pick(&["127.0.0.1", "localhost"])), true)
            } else {
                draw_authority(g, port)
            };
            let name = g.pick(&["Host", "host", "HOST"]);
            let space = g.pick(&[" ", "", "  "]);
            lines.push(format!("{name}:{space}{authority}\r\n"));
            hosts.push((ours, authority.to_ascii_lowercase()));
        }
        let mut origins = Vec::new();
        for _ in 0..*g.weighted(&[(2, 0), (5, 1), (1, 2)]) {
            let (authority, ours) = draw_authority(g, port);
            let origin = match g.int(0u8..10) {
                0 => "null".to_string(),
                1 => format!("https://{authority}"),
                2 => format!("ws://{authority}"),
                3 => authority.clone(),
                _ => format!("http://{authority}"),
            };
            let name = g.pick(&["Origin", "origin", "ORIGIN"]);
            lines.push(format!("{name}: {origin}\r\n"));
            origins.push((ours && origin.starts_with("http://"), authority.to_ascii_lowercase()));
        }
        // in any order
        for i in (1..lines.len()).rev() {
            lines.swap(i, g.int(0..=i));
        }
        let raw = format!("{method} {path} HTTP/1.1\r\n{}\r\n{body}", lines.concat());
        // A POST's origin is the one it is addressed to: `http://` and its `Host`.
        let for_this_server = match hosts.as_slice() {
            [(true, host)] => {
                method != "POST"
                    || match origins.as_slice() {
                        [] => true,
                        [(ours, origin)] => *ours && same_authority(origin, host),
                        _ => false,
                    }
            },
            _ => false,
        };
        (raw, for_this_server, path, status)
    }

    /// Whatever headers a request carries, `ephyra visualize` answers it only
    /// if it is for this server: one `Host` that is `127.0.0.1` or `localhost`,
    /// in any case, with the server's port; and on a POST, no `Origin` or one
    /// that is `http://` and that same `Host`. Anything else is refused with 403
    /// before it is served or acted on. No answer may be framed.
    #[test]
    fn only_this_server_is_answered() {
        let dir = temp_dir("answered");
        fs::write(dir.join("coverage/demo.html"), "<html>demo page</html>").unwrap();
        let targets = dir.join("targets.jsonl");
        let target = "{\"file\":\"a.rs\",\"begin_line\":1,\"end_line\":1}\n";
        let server = start(Options { dir: dir.clone(), port: 0, ..Options::default() }).unwrap();
        let addr = server.addr();
        let mut g = ephyra::Source::new(85, 0);
        // Requests go in batches, all sent before any is read: the server
        // accepts them together.
        for batch in 0..50 {
            fs::write(&targets, target).unwrap();
            let requests: Vec<_> = (0..20).map(|_| draw_request(&mut g, addr.port())).collect();
            let streams: Vec<_> = requests.iter().map(|(raw, ..)| send(addr, raw)).collect();
            let mut clears = false;
            for ((raw, for_this_server, path, status), stream) in requests.iter().zip(streams) {
                let expected = if *for_this_server { *status } else { 403 };
                // Windows can reset a connection, and drop the reply it holds, when many
                // are open (#85 saw it too). That is the transport, not the answer: send
                // that request again, alone; every request here can be repeated.
                let (headers, reply) = try_receive(stream, raw).unwrap_or_else(|e| {
                    match e.kind() {
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => {
                            exchange(addr, raw)
                        },
                        _ => panic!("batch {batch}: {raw:?}: {e}"),
                    }
                });
                let got: u16 = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
                assert_eq!(got, expected, "batch {batch}: {raw:?} was answered {reply:?}");
                assert!(
                    headers.contains("\r\nX-Frame-Options: DENY\r\n"),
                    "batch {batch}: {raw:?} can be framed: {headers}"
                );
                clears |= *for_this_server && *path == "/api/targets/clear";
            }
            let cleared = fs::read_to_string(&targets).unwrap().is_empty();
            assert_eq!(cleared, clears, "batch {batch}: the targets were cleared by {requests:?}");
        }
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn targets_are_validated() {
        assert!(parse_target(b"{\"file\":\"a.rs\",\"begin_line\":1,\"end_line\":1}").is_ok());
        assert!(parse_target(b"{\"file\":\"a.rs\",\"begin_line\":0,\"end_line\":1}").is_err());
        assert!(parse_target(b"{\"file\":\"a\\nb\",\"begin_line\":1,\"end_line\":1}").is_err());
        assert!(parse_target(b"nope").is_err());
    }

    #[test]
    fn run_arguments_follow_the_spec() {
        let extra = vec!["--features".to_string(), "coverage".to_string()];
        let spec = RunSpec {
            package: Some("ephyra".into()),
            kind: "test".into(),
            target: Some("reports".into()),
            test: Some("planted::bst".into()),
        };
        assert_eq!(
            run_args(Some(&spec), &extra, &[]).unwrap(),
            [
                "test",
                "--package=ephyra",
                "--tests",
                "--features",
                "coverage",
                "--",
                "--exact",
                "--",
                "planted::bst"
            ]
        );
        let example = RunSpec {
            package: Some("ephyra".into()),
            kind: "example".into(),
            target: Some("bst".into()),
            test: None,
        };
        assert_eq!(
            run_args(Some(&example), &[], &[]).unwrap(),
            ["run", "--package=ephyra", "--example=bst"]
        );
        assert_eq!(
            run_args(None, &extra, &[]).unwrap(),
            ["test", "--tests", "--features", "coverage"]
        );
        assert!(run_args(Some(&RunSpec { package: None, ..spec }), &[], &[]).is_err());
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("plain"), "plain");
    }

    #[test]
    fn run_values_are_names_and_never_flags() {
        let this = "serve::tests::run_values_are_names_and_never_flags";
        let spec = RunSpec {
            package: Some("ephyra".into()),
            kind: "example".into(),
            target: Some("bst".into()),
            test: Some(this.into()),
        };
        for value in ["--logfile=log", "-p", "-", ""] {
            let value = || Some(value.to_string());
            for (what, spec) in [
                ("package", RunSpec { package: value(), ..spec.clone() }),
                ("target", RunSpec { target: value(), ..spec.clone() }),
                ("test", RunSpec { test: value(), ..spec.clone() }),
            ] {
                for kind in ["test", "example"] {
                    let error =
                        run_args(Some(&RunSpec { kind: kind.into(), ..spec.clone() }), &[], &[])
                            .unwrap_err();
                    assert!(error.ends_with(&format!("is not the name of a {what}")), "{error}");
                }
            }
        }

        // A partial name must match nothing, even with harness options.
        let list = |test: &str, forwarded: &[String]| {
            let spec = RunSpec { kind: "test".into(), test: Some(test.into()), ..spec.clone() };
            let args = run_args(Some(&spec), &[], forwarded).unwrap();
            let (_, harness_args) = split_args(&args);
            let listed = Command::new(std::env::current_exe().unwrap())
                .args(["--list", "--format", "terse"])
                .args(harness_args)
                .output()
                .unwrap();
            assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
            parse_test_list(&String::from_utf8_lossy(&listed.stdout))
        };
        assert_eq!(list(this, &[]), [this]);
        assert_eq!(list(this, &["--exact".into(), "--".into()]), [this]);
        assert!(list("serve::tests::run", &["--nocapture".into()]).is_empty());
        for filter in ["--exact", "--"] {
            assert!(list("serve::tests::run", &["--skip".into(), filter.into()]).is_empty());
        }
    }

    #[test]
    fn runs_are_of_workspace_packages() {
        let members = workspace_members(Path::new(env!("CARGO")));
        assert_eq!(check_package("ephyra-cli", &[], &members), Ok(()));
        for package in ["*", "ephyra-c?i", "ephyra-cli@0.0.1", "other"] {
            assert!(check_package(package, &[], &members).is_err(), "{package}");
        }
        // Without the list of the workspace the runs are in, cargo decides.
        assert_eq!(check_package("other", &[], &[]), Ok(()));
        let elsewhere = ["--manifest-path", "other/Cargo.toml"].map(String::from);
        assert_eq!(check_package("other", &elsewhere, &members), Ok(()));
    }

    /// What cargo, then the test harness, read in a command line: a model of
    /// their command lines from `cargo help test`, `cargo help run` and a test
    /// binary's `--help`, written apart from `run_args`.
    #[derive(Debug, Default)]
    struct Reading {
        command: String,
        packages: Vec<String>,
        examples: Vec<String>,
        features: std::collections::BTreeSet<String>,
        /// Every other cargo option, with its value.
        options: Vec<String>,
        /// The harness's options, or under `cargo run` the example's arguments.
        harness: Vec<String>,
        /// The names the harness selects tests by.
        filters: Vec<String>,
    }

    fn read_command(args: &[String]) -> Reading {
        const CARGO_VALUES: &[&str] = &[
            "--package",
            "-p",
            "--example",
            "--features",
            "-F",
            "--manifest-path",
            "--target-dir",
            "--profile",
            "--target",
            "--test",
            "--bin",
            "--bench",
            "--jobs",
            "-j",
            "--color",
            "--message-format",
            "--config",
            "-Z",
        ];
        const HARNESS_VALUES: &[&str] =
            &["--logfile", "--test-threads", "--format", "--skip", "--color", "-Z"];
        let mut reading = Reading::default();
        let mut it = args.iter().cloned();
        reading.command = it.next().unwrap_or_default();
        while let Some(arg) = it.next() {
            if arg == "--" {
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                // `cargo test [TESTNAME]`, `cargo run [ARGS]`
                match reading.command.as_str() {
                    "run" => reading.harness.push(arg),
                    _ => reading.filters.push(arg),
                }
                continue;
            }
            let short = arg.get(..2).filter(|s| !arg.starts_with("--") && CARGO_VALUES.contains(s));
            let (name, value) = match (arg.split_once('='), short) {
                (Some((name, value)), _) if name.starts_with("--") => {
                    (name.to_string(), Some(value.to_string()))
                },
                (_, Some(short)) if arg.len() > 2 => {
                    (short.to_string(), Some(arg[2..].to_string()))
                },
                _ => (arg.clone(), None),
            };
            let value = match value {
                None if CARGO_VALUES.contains(&name.as_str()) => it.next(),
                value => value,
            };
            match (name.as_str(), value) {
                ("--package" | "-p", Some(value)) => reading.packages.push(value),
                ("--example", Some(value)) => reading.examples.push(value),
                ("--features" | "-F", Some(value)) => {
                    reading
                        .features
                        .extend(value.split([',', ' ']).filter(|f| !f.is_empty()).map(String::from))
                },
                (name, Some(value)) => reading.options.push(format!("{name}={value}")),
                (name, None) => reading.options.push(name.to_string()),
            }
        }
        if reading.command == "run" {
            reading.harness.extend(it);
            return reading;
        }
        while let Some(arg) = it.next() {
            if arg == "--" {
                reading.filters.extend(it.by_ref());
                break;
            }
            if arg.starts_with('-') && arg != "-" {
                // An option and its value, as one: `--skip=--exact`.
                let value = HARNESS_VALUES.contains(&arg.as_str()).then(|| it.next()).flatten();
                reading.harness.push(match value {
                    Some(value) => format!("{arg}={value}"),
                    None => arg,
                });
            } else {
                reading.filters.push(arg);
            }
        }
        reading
    }

    /// A name a request or a report may give: a package's, a target's.
    const NAMES: &[&str] = &[
        "ephyra",
        "ephyra-cli",
        "demo",
        "other",
        "*",
        "ephyra-c?i",
        "ephyra@0.0.1",
        "a=b",
        "two words",
        "",
        "-",
        "-p",
        "-pdemo",
        "--all",
        "--workspace",
        "--ignored",
        "--logfile=log",
        "--exact",
        "--",
    ];

    fn draw_name(g: &mut ephyra::Source) -> Option<String> {
        match g.int(0u8..8) {
            0 => None,
            1 => Some(g.pick(NAMES).to_string()),
            _ => Some(g.pick(&["ephyra", "ephyra-cli", "demo"]).to_string()),
        }
    }

    /// A test's name: one of `tests`, the start of one, or any name.
    fn draw_test(g: &mut ephyra::Source, tests: &[String]) -> Option<String> {
        match g.int(0u8..8) {
            0 | 1 => None,
            2..=4 => Some(g.pick(tests).clone()),
            5 => {
                let test = g.pick(tests);
                Some(test[..g.int(1..test.len())].to_string())
            },
            _ => draw_name(g),
        }
    }

    /// Whatever a request or a report names, `ephyra visualize` runs the
    /// user's command with those names in it as names, or refuses. Read as
    /// cargo and the test harness read it, the command selects the named
    /// package, and the named example, or of the tests exactly the one named;
    /// its options are `--cargo-args`'s and the server's own. It refuses a
    /// value it cannot pass so (empty or like a flag), and a package the
    /// workspace does not have, when cargo metadata says what it has.
    #[test]
    fn a_run_runs_only_what_it_names() {
        let this = std::env::current_exe().unwrap();
        let tests = list_tests(&this, &[]).unwrap();
        assert!(tests.len() > 1, "{tests:?}");
        let mut g = ephyra::Source::new(84, 0);
        for case in 0..300 {
            let mut members = Vec::new();
            for name in ["ephyra", "ephyra-cli", "demo"] {
                if g.int(0u8..4) != 0 {
                    let features = if g.bool() { vec!["coverage".into()] } else { vec![] };
                    members.push(Member { name: name.into(), features, ..Member::default() });
                }
            }
            let mut cargo_args: Vec<String> = match g.int(0u8..4) {
                0 => vec![],
                1 => vec!["--features".into(), "coverage".into()],
                2 => vec!["--features=coverage".into()],
                _ => vec!["-F".into(), "coverage".into()],
            };
            if g.bool() {
                cargo_args.push("--release".into());
            }
            if g.int(0u8..8) == 0 {
                cargo_args.extend(["--manifest-path", "elsewhere/Cargo.toml"].map(String::from));
            }
            let mut harness: Vec<String> =
                ["--nocapture", "--exact", "--test-threads=1", "--show-output"]
                    .into_iter()
                    .filter(|_| g.int(0u8..3) == 0)
                    .map(String::from)
                    .collect();
            // An option whose value looks like an option, or like a test.
            if g.int(0u8..3) == 0 {
                let value = g.pick(&["--exact", "serve::tests::run"]).to_string();
                let at = g.int(0..=harness.len());
                harness.splice(at..at, ["--skip".to_string(), value]);
            }
            if !harness.is_empty() || g.int(0u8..4) == 0 {
                cargo_args.push("--".into());
                cargo_args.extend(harness.iter().cloned());
                if g.int(0u8..4) == 0 {
                    cargo_args.push("--".into());
                }
            }
            let spec = (g.int(0u8..6) != 0).then(|| {
                RunSpec {
                    package: draw_name(&mut g),
                    kind: g.pick(&["test", "example", "bench"]).to_string(),
                    target: draw_name(&mut g),
                    test: draw_test(&mut g, &tests),
                }
            });

            let (given, forwarded) = split_args(&cargo_args);
            let flag_like = |v: &Option<String>| {
                v.as_deref().is_some_and(|v| v.is_empty() || v.starts_with('-'))
            };
            let known = !members.is_empty() && !given.iter().any(|a| a == "--manifest-path");
            let refused = spec.as_ref().is_some_and(|s| {
                [&s.package, &s.target, &s.test].into_iter().any(flag_like)
                    || s.package.is_none()
                    || (s.kind == "example" && s.target.is_none())
                    || (known && members.iter().all(|m| Some(&m.name) != s.package.as_ref()))
            });
            let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            let context =
                format!("case {case}: {spec:?}, --cargo-args {cargo_args:?}, members {names:?}");
            let args = match run_command(spec.as_ref(), &cargo_args, &members) {
                Err(error) => {
                    assert!(refused, "{context}: refused: {error}");
                    continue;
                },
                Ok((args, _)) => {
                    assert!(!refused, "{context}: ran {args:?}");
                    args
                },
            };

            let read = read_command(&args);
            let context = format!("{context}: ran {args:?}, read as {read:?}");
            let user = read_command(&[&["test".to_string()], given].concat());
            let kind = spec.as_ref().map_or("test", |s| s.kind.as_str());
            let mut options = user.options.clone();
            if kind != "example" {
                options.push("--tests".into());
            }
            let sorted = |mut v: Vec<String>| {
                v.sort();
                v
            };
            assert_eq!(sorted(read.options.clone()), sorted(options), "{context}");
            assert!(read.features.is_subset(&user.features), "{context}");
            let package: Vec<String> = spec.iter().filter_map(|s| s.package.clone()).collect();
            assert_eq!(read.packages, package, "{context}");
            if kind == "example" {
                let example: Vec<String> = spec.iter().filter_map(|s| s.target.clone()).collect();
                assert_eq!(read.command, "run", "{context}");
                assert_eq!(read.examples, example, "{context}");
                assert_eq!(read.harness, forwarded, "{context}: the example's arguments");
                assert!(read.filters.is_empty(), "{context}");
                continue;
            }
            assert_eq!(read.command, "test", "{context}");
            assert!(read.examples.is_empty(), "{context}");
            let not_exact = |v: &[String]| -> Vec<String> {
                v.iter().filter(|a| *a != "--exact").cloned().collect()
            };
            let user_harness = read_command(&[&["test".into(), "--".into()], forwarded].concat());
            assert_eq!(not_exact(&read.harness), not_exact(&user_harness.harness), "{context}");
            let Some(test) = spec.and_then(|s| s.test) else {
                assert!(read.filters.is_empty(), "{context}");
                continue;
            };
            assert!(read.harness.iter().any(|a| a == "--exact"), "{context}");
            assert_eq!(
                read.filters,
                [user_harness.filters, vec![test.clone()]].concat(),
                "{context}"
            );

            // And the harness itself selects that test, and no other.
            let listed = Command::new(&this)
                .args(["--list", "--format", "terse"])
                .args(split_args(&args).1)
                .output()
                .unwrap();
            assert!(
                listed.status.success(),
                "{context}: {}",
                String::from_utf8_lossy(&listed.stderr)
            );
            let listed = parse_test_list(&String::from_utf8_lossy(&listed.stdout));
            let expected: Vec<&String> = tests.iter().filter(|t| **t == test).collect();
            assert_eq!(listed.iter().collect::<Vec<_>>(), expected, "{context}: the harness ran");
        }
    }

    #[test]
    fn rustflags_follow_the_flags_cargo_uses() {
        let flags = |instrument: bool, exported: &[(&str, &str)], extra: &[&str]| {
            let options = Options {
                instrument,
                rustflags: extra.iter().map(|f| f.to_string()).collect(),
                // Exported flags: cargo is not asked for its own.
                environment: exported.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Options::default()
            };
            let env = run_env(&options, &|_| ());
            let rustflags =
                |name: &str| env.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            (rustflags("RUSTFLAGS"), rustflags("CARGO_ENCODED_RUSTFLAGS"))
        };
        let link = ["-C", "link-arg=-fprofile-instr-generate"];
        let some = |v: &str| Some(v.to_string());
        // Nothing to add: the exported flags stay as they are.
        assert_eq!(flags(false, &[("RUSTFLAGS", "-D warnings")], &[]), (some("-D warnings"), None));
        assert_eq!(flags(true, &[("RUSTFLAGS", "")], &[]), (some("-C instrument-coverage"), None));
        // The flags of --rustflags follow Cargo's and come before coverage, so
        // the last setting still turns it on.
        assert_eq!(
            flags(true, &[("RUSTFLAGS", "-D warnings")], &link),
            (some("-D warnings -C link-arg=-fprofile-instr-generate -C instrument-coverage"), None)
        );
        assert_eq!(
            flags(false, &[("RUSTFLAGS", "-D warnings")], &link),
            (some("-D warnings -C link-arg=-fprofile-instr-generate"), None)
        );
        // Encoded flags stay encoded, and take precedence over RUSTFLAGS.
        let encoded = [("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1fa b"), ("RUSTFLAGS", "-D warnings")];
        let joined = "--cfg\x1fa b\x1f-C\x1flink-arg=-fprofile-instr-generate";
        assert_eq!(flags(false, &encoded, &link), (some("-D warnings"), some(joined)));
    }

    #[test]
    fn run_environment_routes_every_artifact_through_the_selected_directory() {
        let options = Options {
            dir: PathBuf::from("chosen-artifacts"),
            // Exported flags: cargo is not asked for its own.
            environment: vec![("RUSTFLAGS".into(), String::new())],
            ..Options::default()
        };
        let env: BTreeMap<_, _> = run_env(&options, &|_| ()).into_iter().collect();
        let ends_with = |name: &str, suffix: &str| {
            Path::new(env.get(name).unwrap()).ends_with(Path::new(suffix))
        };

        assert!(ends_with("EPHYRA_REPORT_JSON", "chosen-artifacts/reports.jsonl"));
        assert!(ends_with("EPHYRA_OBSERVATIONS", "chosen-artifacts/observations"));
        assert!(ends_with("EPHYRA_COVERAGE_HTML", "chosen-artifacts/coverage"));
        assert!(ends_with("EPHYRA_COVERAGE_TARGETS", "chosen-artifacts/targets.jsonl"));
        assert!(ends_with("EPHYRA_PROFRAW_DIR", "chosen-artifacts/profraw"));
    }

    #[test]
    fn features_follow_the_selected_package() {
        let members = vec![
            Member {
                name: "ephyra".into(),
                features: vec!["coverage".into(), "serve".into()],
                ..Member::default()
            },
            Member {
                name: "ephyra-locate".into(),
                features: vec!["tracing".into()],
                ..Member::default()
            },
        ];
        let given: Vec<String> = ["--features", "coverage", "--release"].map(String::from).to_vec();
        assert_eq!(
            cargo_args_for(Some("ephyra"), &given, &members),
            (["--release", "--features", "coverage"].map(String::from).to_vec(), vec![])
        );
        let (args, notes) = cargo_args_for(Some("ephyra-locate"), &given, &members);
        assert_eq!(args, ["--release"]);
        assert_eq!(notes, ["  dropped --features coverage: ephyra-locate has no such feature"]);
        // The whole workspace: any member with the feature keeps it.
        assert_eq!(
            cargo_args_for(None, &given, &members).0,
            ["--release", "--features", "coverage"]
        );
        // `pkg/feature` needs that package selected.
        let scoped: Vec<String> = ["--features=ephyra/coverage,tracing"].map(String::from).to_vec();
        assert_eq!(
            cargo_args_for(Some("ephyra-locate"), &scoped, &members).0,
            ["--features", "tracing"]
        );
        assert_eq!(
            cargo_args_for(Some("ephyra"), &scoped, &members).0,
            ["--features", "ephyra/coverage"]
        );
        // Without metadata, pass everything through.
        assert_eq!(
            cargo_args_for(Some("x"), &given, &[]).0,
            ["--release", "--features", "coverage"]
        );
    }

    #[test]
    fn artifacts_and_test_lists_are_parsed() {
        let stdout = concat!(
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/crates/ephyra#0.2.0\",\"target\":{\"kind\":[\"test\"],\"name\":\"reports\"},\"profile\":{\"test\":true},\"executable\":\"/w/target/deps/reports-1\"}\n",
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"registry+https://x#serde@1.0.0\",\"target\":{\"kind\":[\"lib\"],\"name\":\"serde\"},\"profile\":{\"test\":false},\"executable\":null}\n",
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w#ephyra@0.2.0\",\"target\":{\"kind\":[\"example\"],\"name\":\"bst\"},\"profile\":{\"test\":false},\"executable\":\"/w/target/examples/bst\"}\n",
            "{\"reason\":\"build-finished\",\"success\":true}\n",
        );
        let (artifacts, _) = parse_artifacts(stdout);
        assert_eq!(artifacts.len(), 2);
        assert_eq!(
            artifacts[0],
            Artifact {
                package: "ephyra".into(),
                kind: "test".into(),
                name: "reports".into(),
                executable: PathBuf::from("/w/target/deps/reports-1"),
                test: true,
            }
        );
        assert_eq!(
            (artifacts[1].package.as_str(), artifacts[1].kind.as_str()),
            ("ephyra", "example")
        );
        assert_eq!(package_name("registry+https://x#serde@1.0.0"), "serde");
        assert_eq!(parse_test_list("a::b: test\nc: benchmark\nd: test\n"), ["a::b", "d"]);
    }

    #[cfg(unix)]
    #[test]
    fn runs_cargo_and_streams_its_output() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("run");
        let fake = dir.join("fake-cargo.sh");
        fs::write(
            &fake,
            r#"#!/bin/sh
[ "$1" = metadata ] && exec cat "${0%/*}/metadata.json"
cat "${0%/*}/reports.jsonl" >> "$EPHYRA_REPORT_JSON" || exit 1
echo "args: $@"
echo "html: $EPHYRA_COVERAGE_HTML"
echo "flags: $RUSTFLAGS" >&2
sleep 1
exit 3
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let set_packages = |names: &[&str]| {
            let package = |name| {
                json!({
                    "name": name,
                    "features": { "coverage": [] },
                    "manifest_path": "/w/Cargo.toml",
                    "targets": [],
                })
            };
            let packages: Vec<Value> = names.iter().map(package).collect();
            let metadata = json!({ "packages": packages });
            fs::write(dir.join("metadata.json"), metadata.to_string()).unwrap();
        };
        set_packages(&["ephyra"]);
        fs::write(
            dir.join("reports.jsonl"),
            "{\"name\":\"planted::bst\",\"status\":\"Passed\",\"run\":{\"package\":\"ephyra\",\"kind\":\"test\",\"target\":\"reports\",\"test\":\"planted::bst\"}}\n{\"name\":\"old\",\"status\":\"Passed\"}\n{\"name\":\"flag\",\"run\":{\"package\":\"ephyra\",\"kind\":\"test\",\"test\":\"--ignored\"}}\n",
        )
        .unwrap();
        let options = Options {
            dir: dir.join("artifacts"),
            port: 0,
            cargo: fake.clone(),
            cargo_args: ["--features", "coverage", "--", "--nocapture"].map(String::from).into(),
            environment: vec![("RUSTFLAGS".into(), String::new())],
            ..Options::default()
        };
        let server = start(options).unwrap();
        let addr = server.addr();

        // Run all tests in a fresh artifact directory, then rerun a property by name.
        assert_eq!(post(addr, "/api/run", "", "").0, 202);
        let first = wait_idle(addr);
        assert_eq!(first["name"], "all tests");
        assert_eq!(first["status"], 3, "{first}");

        assert_eq!(post(addr, "/api/run", "{\"name\":\"old\"}", "").0, 400, "no run spec");
        assert_eq!(post(addr, "/api/run", "{\"name\":\"nope\"}", "").0, 400);
        for (request, error) in [
            ("{\"name\":\"flag\"}", "`--ignored` is not the name of a test"),
            ("{\"kind\":\"test\",\"package\":\"--all\"}", "`--all` is not the name of a package"),
            ("{\"kind\":\"test\",\"package\":\"*\"}", "the workspace has no package named `*`"),
        ] {
            let refused = post(addr, "/api/run", request, "");
            assert_eq!(refused, (400, json!({ "error": error }).to_string()));
        }
        let (status, body) = post(addr, "/api/run", "{\"name\":\"planted::bst\"}", "");
        assert_eq!((status, body.as_str()), (202, "{\"id\":2}"));
        assert_eq!(post(addr, "/api/run", "{}", "").0, 409, "one run at a time");

        let log = wait_idle(addr);
        assert_eq!(log["status"], 3);
        assert_eq!(log["name"], "planted::bst");
        let lines: Vec<&str> =
            log["lines"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(
            lines.contains(
                &"args: test --package=ephyra --tests --features coverage -- --nocapture --exact -- planted::bst"
            ),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("html: ") && l.ends_with("/coverage")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("instrument-coverage")), "{lines:?}");
        assert_eq!(lines.last().copied(), Some("finished: exit code 3"));

        // Run an explicit spec for a newly added package.
        set_packages(&["ephyra", "p"]);
        let (status, _) = post(
            addr,
            "/api/run",
            "{\"package\":\"p\",\"kind\":\"example\",\"target\":\"ex\"}",
            "",
        );
        assert_eq!(status, 202);
        let command = wait_idle(addr)["command"].to_string();
        assert!(
            command.contains(" run --package=p --example=ex --features coverage -- --nocapture"),
            "{command}"
        );
        server.stop();
        thread::sleep(Duration::from_millis(500));
        let _ = fs::remove_dir_all(&dir);
    }
}
