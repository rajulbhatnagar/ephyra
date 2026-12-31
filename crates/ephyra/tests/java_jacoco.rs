// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The Java worker `ephyra worker-shim java` writes out, driven by `ephyra::worker`
//! under a real JVM and JaCoCo agent: each request's lines are its probes' lines as
//! JaCoCo's Analyzer reports them, and they reach the report, the targets, the grid
//! (with the file's text, below the source directories only) and fault localization; the
//! JVM opens no socket.
//!
//! Needs `java` and `javac` on `PATH` and the JaCoCo jars in the directory
//! `JACOCO_DIR` names: the agent (`jacocoagent.jar` or
//! `org.jacoco.agent-<v>-runtime.jar`), `org.jacoco.core-<v>.jar` and the ASM jars it
//! needs (`asm`, `asm-commons`, `asm-tree`). Skipped, with a notice, without them.
#![cfg(all(feature = "worker", feature = "coverage-model", target_os = "linux"))]

use std::{
    path::{
        Path,
        PathBuf,
    },
    process::Command,
    sync::{
        Arc,
        Mutex,
    },
};

use {
    ephyra::{
        Config,
        Status,
        check,
        config::CoverageTarget,
        gens,
        worker::{
            Env,
            Java,
            Worker,
            WorkerSpec,
        },
    },
    serde_json::Value,
};

const WORKER: &str = include_str!("../../ephyra-cli/src/EphyraWorker.java");
const MAPGEN: &str = include_str!("../../ephyra-cli/src/MapGen.java");

/// The spike's classifier, line for line (its first line, a comment there, is the
/// package here), so its probe sets and the lines JaCoCo's Analyzer gave each are
/// known.
const TARGET: &str = "\
package demo;
public class Target {
    public static String classify(String s) {
        if (s.isEmpty()) return \"empty\";
        if (s.chars().allMatch(Character::isDigit)) return s.length() > 3 ? \"bignum\" : \"num\";
        if (s.contains(\"@\")) return s.endsWith(\".com\") ? \"email.com\" : \"email\";
        if (s.startsWith(\"http\")) {
            try { return \"url:\" + new java.net.URI(s).getScheme(); } catch (Exception e) { return \"badurl\"; }
        }
        String[] parts = s.split(\"\\\\.\");
        if (parts.length == 4) {
            for (String p : parts) { try { if (Integer.parseInt(p) > 255) return \"bad4\"; } catch (NumberFormatException e) { return \"other\"; } }
            return \"ip4\";
        }
        return s.length() > 30 ? \"long\" : \"other\";
    }
}
";

const FRAGILE: &str = "\
package demo;
public class Fragile {
    public static int twice(int n) {
        if (n == 7) throw new IllegalStateException(\"seven\");
        return n * 2;
    }
    public static int never() {
        return 1;
    }
}
";

/// An enum switch: javac adds a synthetic class (`Shade$1`, the switch map), which the
/// agent instruments but JaCoCo's Analyzer does not report.
const SHADE: &str = "\
package demo;
public class Shade {
    enum Color { RED, GREEN, BLUE }
    public static int of(int n) {
        switch (Color.values()[n % 3]) {
            case RED: return 0;
            default: return 0;
        }
    }
}
";

/// A handler whose static initializer fails, and one whose `handle` a package-private
/// class declares (which the worker cannot call).
const BROKEN: &str = "\
package demo;
public class Broken {
    static final int X = Integer.parseInt(\"not a number\");
    public static String handle(String input) { return input; }
}
";
/// A handler whose static initializer throws an `Error`, which the JVM passes on as it
/// is (not in an `ExceptionInInitializerError`).
const ASSERTS: &str = "\
package demo;
public class Asserts {
    static { if (Boolean.parseBoolean(\"true\")) throw new AssertionError(\"bad config\"); }
    public static String handle(String input) { return input; }
}
";
/// A handler in a protected nested class, which the worker can call (its class file says
/// public).
const OUTER: &str = "\
package demo;
public class Outer {
    protected static class H { public static String handle(String input) { return input; } }
}
";
const BASE: &str =
    "package demo;\nclass Base { public static String handle(String input) { return input; } }\n";
const INHERITS: &str = "package demo;\npublic class Inherits extends Base {}\n";

/// The input is a JSON string (`\"12\"`) for the classifier, or a number for `Fragile`.
const HARNESS: &str = "\
package demo;
public class Harness {
    public static String handle(String input) {
        if (input.startsWith(\"\\\"\")) return \"\\\"\" + Target.classify(input.substring(1, input.length() - 1)) + \"\\\"\";
        System.out.println(\"noise the protocol must not see\");
        int n = Integer.parseInt(input.trim());
        return String.valueOf(Fragile.twice(n) + Shade.of(n));
    }
}
";

struct Jars {
    agent: PathBuf,
    tools: Vec<PathBuf>,
}

/// The JaCoCo jars, when `java`, `javac` and `JACOCO_DIR` are there.
fn ready() -> Option<Jars> {
    let skip = |why: &str| {
        eprintln!("skipping the Java worker test: {why}");
        None
    };
    for tool in ["java", "javac"] {
        if !Command::new(tool).arg("-version").output().is_ok_and(|o| o.status.success()) {
            return skip(&format!("no {tool} on PATH"));
        }
    }
    let Some(dir) = std::env::var_os("JACOCO_DIR") else {
        return skip(
            "JACOCO_DIR is not set (a directory with the JaCoCo agent, core and ASM jars)",
        );
    };
    let mut jars: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    jars.retain(|p| p.extension().is_some_and(|e| e == "jar"));
    jars.sort();
    let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
    let agent = jars.iter().find(|p| {
        let n = name(p);
        n == "jacocoagent.jar" || (n.starts_with("org.jacoco.agent") && n.contains("runtime"))
    });
    let tools: Vec<PathBuf> = jars
        .iter()
        .filter(|p| name(p).starts_with("org.jacoco.core") || name(p).starts_with("asm"))
        .cloned()
        .collect();
    match agent {
        Some(agent) if tools.len() >= 2 => Some(Jars { agent: agent.clone(), tools }),
        _ => {
            skip(&format!("{} lacks the JaCoCo agent, core or ASM jars", Path::new(&dir).display()))
        },
    }
}

fn javac(args: &[&str], cwd: &Path) {
    let out = Command::new("javac").args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "javac {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Write and compile the glue and the code under test into `dir`.
fn setup(dir: &Path, jars: &Jars) {
    std::fs::create_dir_all(dir.join("src/demo")).unwrap();
    std::fs::create_dir_all(dir.join("glue")).unwrap();
    std::fs::write(dir.join("glue/EphyraWorker.java"), WORKER).unwrap();
    std::fs::write(dir.join("glue/MapGen.java"), MAPGEN).unwrap();
    std::fs::write(dir.join("src/demo/Target.java"), TARGET).unwrap();
    std::fs::write(dir.join("src/demo/Fragile.java"), FRAGILE).unwrap();
    std::fs::write(dir.join("src/demo/Harness.java"), HARNESS).unwrap();
    std::fs::write(dir.join("src/demo/Shade.java"), SHADE).unwrap();
    std::fs::write(dir.join("src/demo/Broken.java"), BROKEN).unwrap();
    std::fs::write(dir.join("src/demo/Base.java"), BASE).unwrap();
    std::fs::write(dir.join("src/demo/Asserts.java"), ASSERTS).unwrap();
    std::fs::write(dir.join("src/demo/Outer.java"), OUTER).unwrap();
    std::fs::write(dir.join("src/demo/Inherits.java"), INHERITS).unwrap();
    std::fs::write(dir.join("src/.env"), "SECRET=1\n").unwrap();
    javac(
        &[
            "-d",
            "classes",
            "src/demo/Target.java",
            "src/demo/Fragile.java",
            "src/demo/Harness.java",
            "src/demo/Shade.java",
            "src/demo/Broken.java",
            "src/demo/Base.java",
            "src/demo/Inherits.java",
            "src/demo/Asserts.java",
            "src/demo/Outer.java",
        ],
        dir,
    );
    javac(&["-d", "glue", "glue/EphyraWorker.java"], dir);
    let tools: Vec<String> = jars.tools.iter().map(|p| p.display().to_string()).collect();
    javac(&["-cp", &tools.join(":"), "-d", "glue", "glue/MapGen.java"], dir);
}

fn java(jars: &Jars, handler: &str, classes: &str) -> WorkerSpec {
    let java = Java::new(handler, &jars.agent, "demo.*")
        .classpath([classes, "glue"])
        .tools(jars.tools.iter().cloned())
        .sources(["src"]);
    WorkerSpec::java(java).env(Env::clear()).state_dir(None)
}

fn spawn(dir: &Path, jars: &Jars) -> Worker {
    Worker::spawn(java(jars, "demo.Harness", "classes").cwd(dir)).unwrap_or_else(|f| f.fail())
}

fn grid_data(path: &Path) -> Value {
    let html = std::fs::read_to_string(path).unwrap();
    let data = html
        .split("<script id=\"data\" type=\"application/json\">")
        .nth(1)
        .and_then(|rest| rest.split("</script>").next())
        .unwrap();
    serde_json::from_str(data).unwrap()
}

/// The lines of `Target.java` each input ran, read from the report's targets (one per
/// line), are the lines JaCoCo's Analyzer gave the spike's probe sets: 12 shapes, 12
/// distinct probe sets.
#[test]
fn each_request_runs_the_lines_of_its_probes() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    let worker = Arc::new(Mutex::new(spawn(dir, &jars)));
    let source = worker.lock().unwrap().coverage_source();
    let long = "x".repeat(31);
    let cases: [(&str, &[u32]); 12] = [
        ("", &[4]),
        ("12", &[4, 5]),
        ("12345", &[4, 5]),
        ("a@b", &[4, 5, 6]),
        ("a@b.com", &[4, 5, 6]),
        ("http://x/y", &[4, 5, 6, 7, 8]),
        ("http://bad uri", &[4, 5, 6, 7, 8]),
        ("1.2.3.4", &[4, 5, 6, 7, 10, 11, 12, 13]),
        ("300.1.1.1", &[4, 5, 6, 7, 10, 11, 12]),
        ("a.b.c.d", &[4, 5, 6, 7, 10, 11, 12]),
        (&long, &[4, 5, 6, 7, 10, 11, 15]),
        ("x(short)", &[4, 5, 6, 7, 10, 11, 15]),
    ];
    for (i, (input, lines)) in cases.into_iter().enumerate() {
        if i % 2 == 1 {
            // A fresh JVM: its numbering is announced again, and must line up.
            worker.lock().unwrap().recycle();
        }
        let mut config = Config::default()
            .seed(1)
            .tests(1)
            .no_regressions()
            .name("java_lines")
            .coverage_source(source.clone());
        config.coverage.targets_file = None;
        config.coverage.targets =
            (1..=16).map(|l| CoverageTarget::new("demo/Target.java", l..=l)).collect();
        // The guided search mutates the one input into itself: 256 mutations (the
        // default this was written under) say as much as the 100 000 of today's.
        config.target.tests = 256;
        let worker = Arc::clone(&worker);
        let input = input.to_string();
        let report = check(&config, gens::constant(input.clone()), move |s: String| {
            let out: Value = worker.lock().unwrap().call(&s).unwrap_or_else(|f| f.fail());
            assert!(out.is_string(), "{out}");
        });
        let text = report.to_string();
        assert_eq!(report.status, Status::Passed, "{text}");
        let coverage = report.coverage.as_ref().unwrap();
        assert_eq!(coverage.missing, Some(0), "{text}");
        let hit: Vec<u32> =
            coverage.targets.iter().filter(|t| t.hits > 0).map(|t| t.target.begin_line).collect();
        assert_eq!(hit, lines, "{input:?}: {text}");
    }
}

/// A run over the worker: the report names the source, the unreached method, the
/// failing method as the top suspect (the exception's frame is the prior), and the grid
/// shows the file's text; the JVM holds no socket.
#[test]
fn the_java_worker_reports_and_localizes() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    let mut worker = spawn(dir, &jars);
    // After a request is answered, the agent's premain has run: a socket it opened would
    // be held by now.
    // (A classifier input: `Shade` and its switch map stay unloaded until the run.)
    let _: Value = worker.call(&"12").unwrap_or_else(|f| f.fail());
    let pid = worker.pid().unwrap();
    let fds: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .map(|link| link.display().to_string())
        .collect();
    // The agent is loaded (its jar is open), so this is late enough to see its sockets.
    let agent = jars.agent.canonicalize().unwrap().display().to_string();
    assert!(fds.contains(&agent), "{agent} is not open: {fds:?}");
    let sockets: Vec<&String> = fds.iter().filter(|link| link.starts_with("socket:")).collect();
    assert!(sockets.is_empty(), "the JVM holds sockets: {sockets:?}");
    let mut config = Config::default()
        .seed(5)
        .tests(200)
        .no_regressions()
        .name("java_worker")
        .coverage_source(worker.coverage_source())
        .observer(worker.observer());
    config.coverage.targets_file = None;
    config.coverage.html = Some(dir.join("grid"));
    let report = check(&config, gens::int(0i32..=20), move |n| {
        let out: Value = worker.call(&n).unwrap_or_else(|f| f.fail());
        assert!(out.get("exception").is_none(), "{out}");
        assert_eq!(out, n * 2);
    });
    let text = report.to_string();
    eprintln!("{text}");
    assert_eq!(report.status, Status::Failed, "{text}");
    let coverage = report.coverage.as_ref().expect("coverage");
    assert_eq!(coverage.source, "jacoco (probes)", "{text}");
    assert!(!coverage.has_counts && !coverage.novelty_only);
    assert!(text.contains("  coverage source: jacoco (probes), no counts\n"), "{text}");
    assert!(text.contains("  missing coverage: 0 inputs\n"), "{text}");
    assert!(text.contains("  worker: 0 spawns, 0 crashes, 0 timeouts\n"), "{text}");
    for unreached in ["demo::Fragile::never", "demo::Target::classify", "demo::Fragile::<init>"] {
        assert!(coverage.unreached.iter().any(|u| u == unreached), "{unreached}: {text}");
    }
    assert!(report.health.iter().all(|w| w.kind != "coverage_source"), "{text}");
    let locate = report.locate.as_ref().expect("fault localization");
    assert_eq!(locate.suspects[0].function, "demo::Fragile::twice", "{text}");
    let data = grid_data(report.coverage_html.as_ref().unwrap());
    let files = data["files"].as_array().unwrap();
    let fragile = files
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with("src/demo/Fragile.java"))
        .unwrap_or_else(|| panic!("{data}"));
    assert_eq!(fragile["source"][0], "package demo;", "the text below the sources is shown");
}

/// A handler that is not there, or not `public static String handle(String)`, and a
/// classpath entry that is not there, fail the spawn (MapGen checks them), so they are
/// never blamed on an input.
#[test]
fn a_wrong_setup_fails_the_spawn() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    let cases = [
        ("demo.Missing", "classes", "the handler demo.Missing"),
        ("demo.Target", "classes", "the handler demo.Target"),
        ("demo.Inherits", "classes", "declared by demo.Base, cannot be called from outside"),
        ("demo.Harness", "nowhere", "the classpath entry nowhere is not a directory or a file"),
    ];
    for (handler, classes, why) in cases {
        let failure = Worker::spawn(java(&jars, handler, classes).cwd(dir)).unwrap_err();
        let text = failure.to_string();
        assert!(text.contains("MapGen"), "{text}");
        assert!(failure.stderr.text.contains(why), "{why}: {text}");
    }
}

/// A handler whose static initializer fails answers every request with that failure,
/// the same each time, from the same worker: no crash, no restart.
#[test]
fn a_failing_static_initializer_is_every_request_s_exception() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    let cases = [
        ("demo.Broken", "java.lang.NumberFormatException"),
        ("demo.Asserts", "java.lang.AssertionError"),
    ];
    for (handler, exception) in cases {
        let mut worker =
            Worker::spawn(java(&jars, handler, "classes").cwd(dir)).unwrap_or_else(|f| f.fail());
        let outputs: Vec<Value> =
            (0..3).map(|i| worker.call(&i).unwrap_or_else(|f| f.fail())).collect();
        assert_eq!(outputs[0]["exception"], exception, "{outputs:?}");
        assert!(outputs.iter().all(|o| *o == outputs[0]), "{outputs:?}");
        assert_eq!(worker.stats().spawns, 1, "{:?}", worker.warnings());
        assert!(worker.warnings().is_empty(), "{:?}", worker.warnings());
    }
    // A handler the worker can call, though its source says protected.
    let mut worker =
        Worker::spawn(java(&jars, "demo.Outer$H", "classes").cwd(dir)).unwrap_or_else(|f| f.fail());
    assert_eq!(worker.call::<_, Value>(&7).unwrap_or_else(|f| f.fail()), 7);
}

/// A classpath directory reached through a symlink is read, as the JVM reads it, a link
/// cycle inside it is noted and the rest read, and an entry that is no jar is skipped
/// with a note, as the JVM skips it.
#[test]
fn a_linked_directory_is_read_and_a_file_that_is_no_jar_skipped() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    std::os::unix::fs::symlink(dir.join("classes"), dir.join("linked")).unwrap();
    std::os::unix::fs::symlink(".", dir.join("classes/demo/self")).unwrap();
    std::fs::write(dir.join("junk.jar"), "not a zip").unwrap();
    let java = Java::new("demo.Harness", &jars.agent, "demo.*")
        .classpath(["linked", "junk.jar", "glue"])
        .tools(jars.tools.iter().cloned())
        .sources(["src"]);
    let spec = WorkerSpec::java(java).env(Env::clear()).state_dir(None).cwd(dir);
    let worker = Arc::new(Mutex::new(Worker::spawn(spec).unwrap_or_else(|f| f.fail())));
    let source = worker.lock().unwrap().coverage_source();
    let mut config = Config::default()
        .seed(1)
        .tests(1)
        .no_regressions()
        .name("java_linked")
        .coverage_source(source);
    config.coverage.targets_file = None;
    config.coverage.targets =
        (1..=16).map(|l| CoverageTarget::new("demo/Target.java", l..=l)).collect();
    let report = check(&config, gens::constant("12".to_string()), move |s: String| {
        let out: Value = worker.lock().unwrap().call(&s).unwrap_or_else(|f| f.fail());
        assert!(out.is_string(), "{out}");
    });
    let text = report.to_string();
    let coverage = report.coverage.as_ref().unwrap();
    assert_eq!(coverage.missing, Some(0), "{text}");
    let hit: Vec<u32> =
        coverage.targets.iter().filter(|t| t.hits > 0).map(|t| t.target.begin_line).collect();
    assert_eq!(hit, [4, 5], "{text}");
    let notes: Vec<&str> = report
        .health
        .iter()
        .filter(|w| w.kind == "coverage_source")
        .map(|w| w.message.as_str())
        .collect();
    assert!(notes.len() == 1, "{notes:?}");
    assert!(notes[0].starts_with("2 class files or classpath entries"), "{notes:?}");
    assert!(notes[0].contains("(the first: linked/demo/self)"), "{notes:?}");
}

/// An ASM on the classpath of the code under test (an older one a dependency pulls in)
/// does not shadow the one `MapGen` reads classes with: the table is whole.
#[test]
fn the_tools_come_before_the_classpath() {
    let Some(jars) = ready() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    setup(dir, &jars);
    std::fs::create_dir_all(dir.join("shadow-src/org/objectweb/asm")).unwrap();
    std::fs::write(
        dir.join("shadow-src/org/objectweb/asm/ClassReader.java"),
        "package org.objectweb.asm;\npublic class ClassReader {}\n",
    )
    .unwrap();
    javac(&["-d", "shadow", "shadow-src/org/objectweb/asm/ClassReader.java"], dir);
    let java = Java::new("demo.Harness", &jars.agent, "demo.*")
        .classpath(["classes", "shadow", "glue"])
        .tools(jars.tools.iter().cloned())
        .sources(["src"]);
    let spec = WorkerSpec::java(java).env(Env::clear()).state_dir(None).cwd(dir);
    let worker = Arc::new(Mutex::new(Worker::spawn(spec).unwrap_or_else(|f| f.fail())));
    let source = worker.lock().unwrap().coverage_source();
    let mut config = Config::default()
        .seed(1)
        .tests(1)
        .no_regressions()
        .name("java_shadow")
        .coverage_source(source);
    config.coverage.targets_file = None;
    config.coverage.targets =
        (1..=16).map(|l| CoverageTarget::new("demo/Target.java", l..=l)).collect();
    let report = check(&config, gens::constant("12".to_string()), move |s: String| {
        let out: Value = worker.lock().unwrap().call(&s).unwrap_or_else(|f| f.fail());
        assert!(out.is_string(), "{out}");
    });
    let text = report.to_string();
    let hit: Vec<u32> = report
        .coverage
        .as_ref()
        .unwrap()
        .targets
        .iter()
        .filter(|t| t.hits > 0)
        .map(|t| t.target.begin_line)
        .collect();
    assert_eq!(hit, [4, 5], "{text}");
    assert!(report.health.iter().all(|w| w.kind != "coverage_source"), "{text}");
}

/// A Java worker's coverage is JaCoCo's: asking for the LLVM child's too fails the
/// spawn (before `MapGen` runs), instead of reading neither.
#[cfg(feature = "coverage")]
#[test]
fn a_java_worker_with_llvm_coverage_is_refused() {
    let java = Java::new("demo.Harness", "agent.jar", "demo.*").classpath(["classes"]);
    let spec = WorkerSpec::java(java).llvm_coverage("java").env(Env::clear()).state_dir(None);
    let failure = Worker::spawn(spec).unwrap_err();
    assert!(failure.to_string().contains("cannot also have llvm_coverage"), "{failure}");
}
