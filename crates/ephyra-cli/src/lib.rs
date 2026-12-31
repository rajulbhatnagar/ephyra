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

/// The worker files `ephyra worker-shim <language>` writes out, by language: each
/// file's name and contents.
pub fn worker_shim(language: &str) -> Option<(&'static str, &'static str)> {
    match language {
        "python" => Some(("ephyra_worker.py", PYTHON_SHIM)),
        _ => None,
    }
}

/// Write the worker file of `language` into `dir` (created if needed); refuses to
/// replace a file that differs, unless `force`. Returns the path written.
pub fn write_worker_shim(
    language: &str,
    dir: &std::path::Path,
    force: bool,
) -> std::io::Result<std::path::PathBuf> {
    let (name, text) = worker_shim(language).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("no worker shim for `{language}` (there is: python)"),
        )
    })?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    match std::fs::read(&path) {
        Ok(existing) if existing == text.as_bytes() => return Ok(path),
        Ok(_) if !force => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and differs; pass --force to replace it", path.display()),
            ));
        },
        _ => {},
    }
    std::fs::write(&path, text)?;
    Ok(path)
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
}

#[cfg(doctest)]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
