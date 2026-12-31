// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The `ephyra` command, as a library: [`serve`] runs properties into one
//! artifact directory and serves them on a local page, and [`check`] reads
//! the workspace's `#[ephyra::test]` and `#[ephyra::generator]`
//! functions from source and runs the checks of its generators and
//! strategies.

pub mod check;
mod index;
pub mod serve;

/// The guide `ephyra guide` prints, for whoever writes generators and
/// strategies. Its examples are tested here.
pub const GUIDE: &str = include_str!("../GUIDE.md");

/// The Python worker `ephyra worker-shim python` writes out, `ephyra_worker.py`:
/// it answers `ephyra::worker` requests and reports each request's line coverage
/// (Python 3.12 and later, with `sys.monitoring`) in the wire format of
/// `ephyra::coverage::wire`.
pub const PYTHON_SHIM: &str = include_str!("ephyra_worker.py");

/// The Java worker `ephyra worker-shim java` writes out, `EphyraWorker.java`: it
/// answers `ephyra::worker` requests under the JaCoCo agent with each request's
/// execution data (`ephyra::worker::Java`).
pub const JAVA_WORKER: &str = include_str!("EphyraWorker.java");

/// `MapGen.java`, which `ephyra worker-shim java` writes out next to the Java worker: it
/// builds the probe -> line table once, when the worker starts, with JaCoCo's Analyzer.
pub const JAVA_MAPGEN: &str = include_str!("MapGen.java");

/// Every file `ephyra worker-shim <language>` writes out: its name and contents.
pub fn worker_shims(language: &str) -> Option<Vec<(&'static str, &'static str)>> {
    match language {
        "java" => Some(vec![("EphyraWorker.java", JAVA_WORKER), ("MapGen.java", JAVA_MAPGEN)]),
        other => worker_shim(other).map(|file| vec![file]),
    }
}

/// The worker file `ephyra worker-shim <language>` writes out, for a language with one
/// file: its name and contents.
pub fn worker_shim(language: &str) -> Option<(&'static str, &'static str)> {
    match language {
        "python" => Some(("ephyra_worker.py", PYTHON_SHIM)),
        _ => None,
    }
}

/// Write the worker file of `language` into `dir` (created if needed); refuses to
/// replace a file that differs, unless `force`. Returns the path written (the first
/// file's, for a language with several: see [`write_worker_shims`]).
pub fn write_worker_shim(
    language: &str,
    dir: &std::path::Path,
    force: bool,
) -> std::io::Result<std::path::PathBuf> {
    Ok(write_worker_shims(language, dir, force)?.remove(0))
}

/// Write every worker file of `language` into `dir` (created if needed); refuses, before
/// writing any, to replace a file that differs, unless `force`. Returns the paths.
pub fn write_worker_shims(
    language: &str,
    dir: &std::path::Path,
    force: bool,
) -> std::io::Result<Vec<std::path::PathBuf>> {
    let files = worker_shims(language).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("no worker shim for `{language}` (there is: python, java)"),
        )
    })?;
    std::fs::create_dir_all(dir)?;
    let mut write = Vec::new();
    for (name, text) in &files {
        let path = dir.join(name);
        match std::fs::read(&path) {
            Ok(existing) if existing == text.as_bytes() => {},
            Ok(_) if !force => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} exists and differs; pass --force to replace it", path.display()),
                ));
            },
            _ => write.push((path.clone(), *text)),
        }
    }
    for (path, text) in write {
        std::fs::write(path, text)?;
    }
    Ok(files.iter().map(|(name, _)| dir.join(name)).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_python_shim_is_written_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = super::write_worker_shim("python", dir.path(), false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), super::PYTHON_SHIM);
        assert!(super::write_worker_shim("python", dir.path(), false).is_ok(), "same text");
        std::fs::write(&path, "edited").unwrap();
        let refused = super::write_worker_shim("python", dir.path(), false).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
        super::write_worker_shim("python", dir.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), super::PYTHON_SHIM);
        assert!(super::write_worker_shim("cobol", dir.path(), false).is_err());
    }

    #[test]
    fn the_java_shims_are_written_together() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::write_worker_shims("java", dir.path(), false).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), super::JAVA_WORKER);
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), super::JAVA_MAPGEN);
        // An edited MapGen.java stops both from being written.
        std::fs::write(&paths[1], "edited").unwrap();
        std::fs::write(&paths[0], "old").unwrap();
        let refused = super::write_worker_shims("java", dir.path(), false).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "old");
        super::write_worker_shims("java", dir.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), super::JAVA_MAPGEN);
    }
}

#[cfg(doctest)]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
