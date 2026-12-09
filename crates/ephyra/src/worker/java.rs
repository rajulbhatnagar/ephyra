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
    time::Duration,
};

use serde_json::Value;

use {
    super::{
        FailureKind,
        Tail,
        Worker,
        WorkerFailure,
        WorkerSpec,
    },
    crate::coverage::jacoco::ProbeTable,
};

/// The glue's own classes, which are never covered.
const GLUE: &str = "EphyraWorker:EphyraWorker$*:MapGen:MapGen$*";

/// The longest table `MapGen` may answer with, in bytes.
const MAX_TABLE: usize = 64 << 20;

/// How long `MapGen` may take by default.
const TABLE_TIMEOUT: Duration = Duration::from_secs(300);

/// The environment variables a JVM reads options from (HotSpot's, the `java` launcher's,
/// OpenJ9's and IBM's), which never reach a Java worker unless
/// [`Env::set`](super::Env::set) sets them: they could load another agent (a
/// debugger's, which listens on a port) or change the coverage agent's options.
const JVM_OPTION_VARIABLES: [&str; 5] = [
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "_JAVA_OPTIONS",
    "OPENJ9_JAVA_OPTIONS",
    "IBM_JAVA_OPTIONS",
];

/// A JVM's environment: `env` without the JVM option variables, except those `spec`
/// sets explicitly.
pub(super) fn jvm_env(
    mut env: Vec<(OsString, OsString)>,
    spec: &super::Env,
) -> Vec<(OsString, OsString)> {
    env.retain(|(key, _)| {
        !JVM_OPTION_VARIABLES.iter().any(|v| key == v) || spec.set.iter().any(|(set, _)| set == key)
    });
    env
}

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
/// The handler is a public class (in the default package too) with
/// `public static String handle(String input)`: the input
/// is the request's JSON text, and it returns the output's. What it throws becomes the
/// output `{"exception": "<class>", "message": "<text>"}` of its root cause (the
/// innermost cause, at most 16 deep), and the innermost frame of that cause in a
/// covered class is where the request failed, for fault localization. Whatever it prints goes to stderr.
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
/// - **No port is opened** by what ephyra starts: the agent runs with `output=none`, and
///   the JVM option variables (`JAVA_TOOL_OPTIONS`, `JDK_JAVA_OPTIONS`, `_JAVA_OPTIONS`,
///   `OPENJ9_JAVA_OPTIONS`, `IBM_JAVA_OPTIONS`) do not reach the JVM, even with
///   [`Env::inherit`](super::Env::inherit), unless set with
///   [`Env::set`](super::Env::set). Options given with [`jvm_args`](Self::jvm_args)
///   (a debugger's `-agentlib:jdwp`, say) are the caller's, and not checked.
/// - **The table** is built by `MapGen` at each [`Worker::spawn`], with one Analyzer
///   pass per probe: seconds for a few hundred classes, more for large ones; narrow the
///   includes, or raise [`table_timeout`](Self::table_timeout) (the spec's own timeouts
///   do not apply to it). `MapGen` also checks the handler's class and signature on the
///   worker's classpath, so a missing or wrong one fails the spawn, not the first input;
///   it does not run its static initializer, and a failing one is the exception of every
///   request.
/// - **The class files** `MapGen` reads (the classpath's, matching the includes) must
///   be the ones the agent instruments, since a class is known by the CRC64 of its class
///   file, and `MapGen` must run with the agent's JaCoCo version. A class that ran but
///   is not in the table is noted in the report's health, and a request under another
///   JaCoCo is missing.
/// - **Static initializers** run when a class is first used, the handler's included, so
///   their lines are the coverage of the request that first used it. A class the agent
///   instruments that the table cannot hold (a class file JaCoCo cannot read) is noted in
///   the report's health. Stack traces are kept for every throw
///   (`-XX:-OmitStackTraceInFastThrow`), so a failure keeps its location however often
///   it happens.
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
    table_timeout: Duration,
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
            table_timeout: TABLE_TIMEOUT,
        }
    }

    /// How long `MapGen` may take to build the table, at each spawn. Default 5 minutes.
    pub fn table_timeout(mut self, timeout: Duration) -> Self {
        self.table_timeout = timeout;
        self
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
    /// `MapGen`. A debugger's `-agentlib:jdwp` would attach to `MapGen` first (and with
    /// `suspend=y` hold it until [`table_timeout`](Self::table_timeout)); give it with
    /// `Env::set("JDK_JAVA_OPTIONS", ..)` only once the table is built, or not at all.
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
        if let Some(entry) = self.classpath.iter().chain(&self.tools).find(|e| {
            let bytes = e.as_os_str().as_encoded_bytes();
            bytes.is_empty() || bytes.contains(&b':') || bytes.contains(&b'*')
        }) {
            return Err(format!(
                "the classpath entry {entry:?} is empty, or has a `:` (the classpath \
                 separator) or a `*` (a wildcard MapGen does not read): name each directory \
                 and jar"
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
        agent.push(format!(
            "=includes={},excludes={GLUE},output=none,sessionid=ephyra",
            java.includes
        ));
        let classpath = Java::joined(&java.classpath.iter().collect::<Vec<_>>());
        // Before the caller's options, which may override it.
        let mut spec = WorkerSpec::new(&java.program)
            .args(["-XX:-OmitStackTraceInFastThrow"])
            .args(java.jvm_args.iter().cloned())
            .args([agent, "-cp".into(), classpath, "EphyraWorker".into(), (&java.handler).into()])
            .max_message(16 << 20);
        spec.java = Some(Arc::new(java));
        spec.jvm = true;
        spec
    }
}

/// Build the probe table of a Java spec before its worker starts: run `MapGen` once,
/// with the worker's working directory and environment, within `table_timeout` (and
/// the spec's `grace`). Adds the source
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
    if !cwd.join(&java.agent).is_file() {
        return Err(fail(
            format!("the Java worker: the JaCoCo agent {} is not a file", java.agent.display()),
            Tail::default(),
        ));
    }
    // The tools first: an ASM or JaCoCo of the code under test must not shadow them.
    let classpath: Vec<&PathBuf> = java.tools.iter().chain(&java.classpath).collect();
    let mut mapgen = WorkerSpec::new(&java.program)
        .args(java.jvm_args.iter().cloned())
        .args(["-cp".into(), Java::joined(&classpath), OsString::from("MapGen")])
        .args([java.handler.as_str(), java.includes.as_str(), GLUE])
        .args(java.classpath.iter().map(|e| e.as_os_str().to_owned()))
        .cwd(cwd)
        .env(spec.env.clone())
        .timeout(java.table_timeout)
        .startup_timeout(Duration::ZERO)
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
        sources.iter().find(|(_, at)| at.join(rel).is_file()).map_or_else(
            || rel.to_string(),
            |(dir, _)| dir.join(rel).to_string_lossy().into_owned(),
        )
    };
    let table = ProbeTable::from_mapgen(&table, name).map_err(|why| {
        fail(format!("MapGen's probe -> line table is refused: {why}"), Tail::default())
    })?;
    spec.source_roots.extend(sources.into_iter().map(|(_, at)| at));
    Ok(Arc::new(table))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::worker::Env,
    };

    #[test]
    fn jvm_option_variables_reach_a_jvm_only_when_set() {
        let parent: Vec<(OsString, OsString)> = [
            ("JAVA_TOOL_OPTIONS", "-agentlib:jdwp=transport=dt_socket,server=y,address=5005"),
            ("JDK_JAVA_OPTIONS", "-Dx=1"),
            ("_JAVA_OPTIONS", "-Dy=1"),
            ("OPENJ9_JAVA_OPTIONS", "-Xjit:count=0"),
            ("IBM_JAVA_OPTIONS", "-Dz=1"),
            ("LANG", "C"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let inherit = Env::inherit();
        let keys = |env: Vec<(OsString, OsString)>| -> Vec<OsString> {
            env.into_iter().map(|(k, _)| k).collect()
        };
        assert_eq!(keys(jvm_env(inherit.resolve(parent.clone()), &inherit)), ["LANG"]);
        let passed = Env::clear().pass(["JAVA_TOOL_OPTIONS"]);
        assert!(keys(jvm_env(passed.resolve(parent.clone()), &passed)).is_empty());
        let set = Env::inherit().set("_JAVA_OPTIONS", "-Xmx64m");
        assert_eq!(keys(jvm_env(set.resolve(parent), &set)), ["LANG", "_JAVA_OPTIONS"]);
    }

    #[test]
    fn settings_that_would_change_the_agent_s_options_are_refused() {
        let ok =
            Java::new("demo.Harness", "jacoco/agent.jar", "demo.*:other.Thing").classpath(["c"]);
        assert_eq!(ok.check(), Ok(()));
        for bad in [
            ok.clone().classpath(["a:b"]),
            Java::new("demo.Harness", "jacoco/agent.jar", "demo.*,output=tcpserver")
                .classpath(["c"]),
            Java::new("demo.Harness", "jacoco/agent.jar", "demo.* x").classpath(["c"]),
            Java::new("demo.Harness", "a=b.jar", "demo.*").classpath(["c"]),
            Java::new("demo.Harness", "agent.jar", "").classpath(["c"]),
            Java::new("", "agent.jar", "demo.*").classpath(["c"]),
            Java::new("demo.Harness", "agent.jar", "demo.*"),
            ok.clone().classpath(["lib/*"]),
            ok.clone().tools([""]),
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        let spec = WorkerSpec::java(ok);
        assert!(spec.args.iter().any(|a| a == "-XX:-OmitStackTraceInFastThrow"));
        let agent =
            spec.args.iter().find(|a| a.to_string_lossy().starts_with("-javaagent:")).unwrap();
        assert_eq!(
            agent.to_string_lossy(),
            "-javaagent:jacoco/agent.jar=includes=demo.*:other.Thing,excludes=EphyraWorker:\
             EphyraWorker$*:MapGen:MapGen$*,output=none,sessionid=ephyra"
        );
    }
}
