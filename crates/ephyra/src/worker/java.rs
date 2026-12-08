// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! A JVM worker under the JaCoCo agent: [`Java`] and [`WorkerSpec::java`].

use std::{
    ffi::OsString,
    io,
    path::{
        Path,
        PathBuf,
    },
    sync::Arc,
};

use serde_json::Value;

use super::{
    FailureKind,
    Tail,
    Worker,
    WorkerFailure,
    WorkerSpec,
};
use crate::coverage::jacoco::ProbeTable;

/// The glue's own classes, which are never covered.
const GLUE: &str = "EphyraWorker:EphyraWorker$*:MapGen:MapGen$*";

/// The longest table `MapGen` may answer with, in bytes.
const MAX_TABLE: usize = 64 << 20;

/// The environment variables a JVM reads options from, which never reach a Java worker
/// unless [`Env::set`](super::Env::set) sets them: they could load another agent (a
/// debugger's, which listens on a port) or change the coverage agent's options.
pub(super) const JVM_OPTION_VARIABLES: [&str; 3] =
    ["JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS", "_JAVA_OPTIONS"];

/// How to run a JVM worker with JaCoCo coverage, for [`WorkerSpec::java`].
///
/// The worker is `EphyraWorker`, and the probe -> line table is built by `MapGen`, once,
/// when the worker is spawned: `ephyra worker-shim java` writes out both. Compile them
/// into a directory on the [classpath](Self::classpath), `MapGen` with JaCoCo core and
/// ASM (the [tools](Self::tools)):
///
/// ```text
/// ephyra worker-shim java --out glue
/// javac -d glue glue/EphyraWorker.java
/// javac -cp jacoco/org.jacoco.core.jar:jacoco/asm.jar:jacoco/asm-commons.jar:jacoco/asm-tree.jar \
///     -d glue glue/MapGen.java
/// ```
///
/// The handler is a class with `public static String handle(String input)`: the input
/// is the request's JSON text, and it returns the output's. What it throws becomes the
/// output `{"exception": "<class>", "message": "<text>"}`, and the innermost frame of
/// its root cause in a covered class is where the request failed, for fault
/// localization. Whatever it prints goes to stderr.
///
/// ```no_run
/// use ephyra::worker::{Java, Worker, WorkerSpec};
///
/// let java = Java::new("com.example.Harness", "jacoco/jacocoagent.jar", "com.example.*")
///     .classpath(["target/classes", "glue"])
///     .tools(["jacoco/org.jacoco.core.jar", "jacoco/asm.jar", "jacoco/asm-commons.jar", "jacoco/asm-tree.jar"])
///     .sources(["src/main/java"]);
/// let worker = Worker::spawn(WorkerSpec::java(java)).unwrap_or_else(|f| f.fail());
/// ```
///
/// - **Coverage** is per request and by line, without counts (`coverage source: jacoco
///   (probes), no counts`): the lines of a request are the union of the lines of the
///   probes it set, as JaCoCo's Analyzer reports them.
/// - **No port is opened:** the agent runs with `output=none`. The JVM option
///   variables (`JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`, `_JAVA_OPTIONS`) do not reach
///   the JVM, even with [`Env::inherit`](super::Env::inherit), unless set with
///   [`Env::set`](super::Env::set); give JVM options with [`jvm_args`](Self::jvm_args).
/// - **The class files** `MapGen` reads (the classpath's, matching the includes) must
///   be the ones the agent instruments, since a class is known by the CRC64 of its class
///   file, and `MapGen` must run with the agent's JaCoCo version. A class that ran but
///   is not in the table is noted in the report's health, and a request under another
///   JaCoCo is missing.
/// - **Static initializers** run when a class is first used, so their lines are the
///   coverage of the request that first used it.
/// - A crash (`Runtime.halt`, a JVM abort) loses that request's coverage: it is
///   missing. Coverage from threads the request did not start, but that run covered
///   code during it, is the request's.
/// - Paths are the worker's: relative ones are taken from its
///   [working directory](WorkerSpec::cwd).
#[derive(Clone, Debug)]
pub struct Java {
    program: PathBuf,
    handler: String,
    agent: PathBuf,
    includes: String,
    classpath: Vec<PathBuf>,
    tools: Vec<PathBuf>,
    sources: Vec<PathBuf>,
    jvm_args: Vec<OsString>,
}

impl Java {
    /// A worker that calls `handler`'s `handle`, under the JaCoCo agent jar `agent`
    /// (`jacocoagent.jar`, or `org.jacoco.agent-<version>-runtime.jar`), covering the
    /// classes `includes` names: JaCoCo's syntax, class names with `*` and `?`, several
    /// separated by `:` (`com.example.*:org.acme.Parser`).
    pub fn new(
        handler: impl Into<String>,
        agent: impl Into<PathBuf>,
        includes: impl Into<String>,
    ) -> Self {
        Java {
            program: PathBuf::from("java"),
            handler: handler.into(),
            agent: agent.into(),
            includes: includes.into(),
            classpath: Vec::new(),
            tools: Vec::new(),
            sources: Vec::new(),
            jvm_args: Vec::new(),
        }
    }

    /// The `java` to run. Default `java`, looked up in `PATH`.
    pub fn program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = program.into();
        self
    }

    /// Append classpath entries (directories and jars): the code under test, the
    /// handler, and the compiled `EphyraWorker` and `MapGen`. `MapGen` reads the covered
    /// classes from these entries.
    pub fn classpath<P: Into<PathBuf>>(mut self, entries: impl IntoIterator<Item = P>) -> Self {
        self.classpath.extend(entries.into_iter().map(Into::into));
        self
    }

    /// Append what `MapGen` needs beyond the classpath: the JaCoCo core jar of the
    /// agent's version, and the ASM jars it depends on (`asm`, `asm-commons`,
    /// `asm-tree`).
    pub fn tools<P: Into<PathBuf>>(mut self, jars: impl IntoIterator<Item = P>) -> Self {
        self.tools.extend(jars.into_iter().map(Into::into));
        self
    }

    /// Append source directories (`src/main/java`): a covered class's file is named
    /// below the first of them that has it, and the coverage grid shows the files below
    /// them (they become [source roots](WorkerSpec::source_roots)). Without them a file is
    /// named by its package path (`com/example/Parser.java`), and shown without its text.
    pub fn sources<P: Into<PathBuf>>(mut self, dirs: impl IntoIterator<Item = P>) -> Self {
        self.sources.extend(dirs.into_iter().map(Into::into));
        self
    }

    /// Append JVM options (`-Xmx512m`), given before the agent, to the worker and to
    /// `MapGen`.
    pub fn jvm_args<A: Into<OsString>>(mut self, args: impl IntoIterator<Item = A>) -> Self {
        self.jvm_args.extend(args.into_iter().map(Into::into));
        self
    }

    /// What is wrong with these settings, if anything.
    fn check(&self) -> Result<(), String> {
        let bad_pattern = |c: char| c == ',' || c == '=' || c.is_whitespace() || c.is_control();
        if self.includes.is_empty() || self.includes.contains(bad_pattern) {
            return Err(format!(
                "the includes {:?} must be class name patterns separated by `:`, without `,`, \
                 `=`, spaces or control characters",
                self.includes
            ));
        }
        if self.handler.is_empty() || self.handler.contains(bad_pattern) {
            return Err(format!("the handler {:?} is not a class name", self.handler));
        }
        if self.agent.as_os_str().as_encoded_bytes().contains(&b'=') {
            return Err(format!(
                "the agent's path {} has a `=`, which the JVM reads as the start of its options",
                self.agent.display()
            ));
        }
        if let Some(entry) = self
            .classpath
            .iter()
            .chain(&self.tools)
            .find(|e| e.as_os_str().as_encoded_bytes().contains(&b':'))
        {
            return Err(format!(
                "the classpath entry {} has a `:`, the classpath separator",
                entry.display()
            ));
        }
        if self.classpath.is_empty() {
            return Err("the classpath is empty: it needs the glue and the code under test".into());
        }
        Ok(())
    }

    fn joined(entries: &[&PathBuf]) -> OsString {
        let mut out = OsString::new();
        for (i, entry) in entries.iter().enumerate() {
            if i > 0 {
                out.push(":");
            }
            out.push(entry.as_os_str());
        }
        out
    }
}

impl WorkerSpec {
    /// A JVM worker under the JaCoCo agent, whose [`coverage_source`](Worker::coverage_source)
    /// reports the lines each request ran: see [`Java`]. The other settings are
    /// [`WorkerSpec::new`]'s, except a longest reply of 16 MiB; arguments appended
    /// with [`args`](Self::args) go to the handler's class, after its name, and are not
    /// read.
    pub fn java(java: Java) -> WorkerSpec {
        let mut agent = OsString::from("-javaagent:");
        agent.push(java.agent.as_os_str());
        agent.push(format!("=includes={},excludes={GLUE},output=none,sessionid=ephyra", java.includes));
        let classpath = Java::joined(&java.classpath.iter().collect::<Vec<_>>());
        let mut spec = WorkerSpec::new(&java.program)
            .args(java.jvm_args.iter().cloned())
            .args([agent, "-cp".into(), classpath, "EphyraWorker".into(), (&java.handler).into()])
            .max_message(16 << 20);
        spec.java = Some(Arc::new(java));
        spec.jvm = true;
        spec
    }
}

/// Build the probe table of a Java spec before its worker starts: run `MapGen` once,
/// with the worker's working directory, environment and time limits. Adds the source
/// directories to the spec's source roots. `cwd` is the worker's (absolute).
pub(super) fn prepare(
    spec: &mut WorkerSpec,
    java: &Java,
    cwd: &Path,
) -> Result<Arc<ProbeTable>, WorkerFailure> {
    let fail = |why: String, stderr: Tail| {
        WorkerFailure {
            kind: FailureKind::Spawn(io::Error::other(why)),
            request: 0,
            served: 0,
            stderr,
        }
    };
    java.check().map_err(|why| fail(format!("the Java worker: {why}"), Tail::default()))?;
    let classpath: Vec<&PathBuf> = java.classpath.iter().chain(&java.tools).collect();
    let mut mapgen = WorkerSpec::new(&java.program)
        .args(java.jvm_args.iter().cloned())
        .args(["-cp".into(), Java::joined(&classpath), OsString::from("MapGen")])
        .args([java.includes.as_str(), GLUE])
        .args(java.classpath.iter().map(|e| e.as_os_str().to_owned()))
        .cwd(cwd)
        .env(spec.env.clone())
        .timeout(spec.timeout)
        .startup_timeout(spec.startup_timeout)
        .grace(spec.grace)
        .stderr_tail(spec.stderr_tail)
        .max_message(MAX_TABLE)
        // Short-lived, and killed with this thread (the parent-death signal) or on drop.
        .state_dir(None);
    mapgen.jvm = true;
    let table: Result<Value, WorkerFailure> =
        Worker::spawn(mapgen).and_then(|mut worker| worker.call(&Value::Null));
    let table = table.map_err(|failure| {
        fail(
            format!(
                "MapGen, which builds the Java worker's probe -> line table, failed: {}",
                failure.what()
            ),
            failure.stderr,
        )
    })?;
    let sources: Vec<(PathBuf, PathBuf)> =
        java.sources.iter().map(|dir| (dir.clone(), cwd.join(dir))).collect();
    let name = |rel: &str| {
        sources
            .iter()
            .find(|(_, at)| at.join(rel).is_file())
            .map_or_else(|| rel.to_string(), |(dir, _)| dir.join(rel).to_string_lossy().into_owned())
    };
    let table = ProbeTable::from_mapgen(&table, name).map_err(|why| {
        fail(format!("MapGen's probe -> line table is refused: {why}"), Tail::default())
    })?;
    spec.source_roots.extend(sources.into_iter().map(|(_, at)| at));
    Ok(Arc::new(table))
}
