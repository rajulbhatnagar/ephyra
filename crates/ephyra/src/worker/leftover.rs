// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Records of live workers, so that a later run can report a worker that outlived the
//! process that started it. Leftovers are reported, never signalled.
//!
//! Each live worker has a file `<state dir>/<pgid>` holding its pid and start time and
//! its parent's. A record whose parent is gone is a leftover while its worker's pid is
//! alive with the recorded start time; otherwise the worker is gone and the record is
//! deleted. A record whose parent is still alive belongs to a running process (this one,
//! or a concurrent run) and is left alone. Nothing is deleted by age.

use std::{
    fs,
    io::{
        Read,
        Write,
    },
    os::unix::fs::OpenOptionsExt,
    path::{
        Path,
        PathBuf,
    },
};

/// A worker that outlived the process that started it, found by a later
/// [`Worker::spawn`](super::Worker::spawn). It is reported, never signalled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// The worker's pid, which is also its process-group id.
    pub pid: u32,
    /// The pid of the process that started it, now gone.
    pub parent: u32,
    /// The record that names it.
    pub record: PathBuf,
}

/// A record's contents.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
struct Record {
    pid: u32,
    start: u64,
    parent: u32,
    parent_start: u64,
}

/// The start time of `pid` in clock ticks since boot, and whether it has exited: fields
/// 22 and 3 of `/proc/<pid>/stat`, where a zombie is `Z` and a process being reaped `X`
/// (or `x`). `None` once the process is gone.
pub(super) fn start_time(pid: u32) -> Option<(u64, bool)> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(stat: &str) -> Option<(u64, bool)> {
    // The command name, field 2, is in parentheses and may hold anything.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let exited = matches!(fields.next()?, "Z" | "X" | "x");
    let start = fields.nth(18)?.parse().ok()?;
    Some((start, exited))
}

/// Whether `pid` is a live (not exited) process that started at `start`.
fn alive(pid: u32, start: u64) -> bool {
    start_time(pid) == Some((start, false))
}

/// Whether `dir` can hold records. Given relative by the spec (`base` is then the working
/// directory at spawn), it must be a directory itself, not a symlink to one, and so must
/// every component of it below `base`: records are never written through a link someone
/// planted in the tree. An absolute directory is the spec's choice, links and all.
fn real_dir(dir: &Path, base: Option<&Path>) -> bool {
    let is_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir());
    let Some((base, below)) = base.and_then(|b| Some((b, dir.strip_prefix(b).ok()?))) else {
        return fs::metadata(dir).is_ok_and(|m| m.is_dir());
    };
    let mut at = base.to_path_buf();
    for part in below.components() {
        at.push(part);
        if !is_dir(&at) {
            return false;
        }
    }
    true
}

/// Create the state directory `dir` if it is missing, or say why it cannot hold records.
/// Below `base` (see [`real_dir`]), each missing component is made one at a time, after
/// the ones above it were found to be real directories, so nothing is made through a
/// link.
pub(super) fn prepare(dir: &Path, base: Option<&Path>) -> Result<(), String> {
    let made =
        |at: &Path, error: std::io::Error| format!("{} could not be made: {error}", at.display());
    match base.and_then(|b| Some((b, dir.strip_prefix(b).ok()?))) {
        Some((base, below)) => {
            let mut at = base.to_path_buf();
            for part in below.components() {
                at.push(part);
                match fs::symlink_metadata(&at) {
                    Ok(m) if m.file_type().is_dir() => {},
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(format!("{} is a symlink", at.display()));
                    },
                    Ok(_) => return Err(format!("{} is not a directory", at.display())),
                    // mkdir does not follow a link planted since: it fails on it.
                    Err(_) => {
                        if let Err(error) = fs::create_dir(&at)
                            && !real_dir(&at, Some(base))
                        {
                            return Err(made(&at, error));
                        }
                    },
                }
            }
        },
        None => fs::create_dir_all(dir).map_err(|error| made(dir, error))?,
    }
    if real_dir(dir, base) {
        Ok(())
    } else {
        Err(format!("{} is not a directory of its own", dir.display()))
    }
}

/// Write the record of worker `pid` in `dir`; its path, if that worked. A worker without a record
/// is still torn down; only the leftover report misses it. The file is created anew,
/// never opened through a symlink or onto a FIFO.
pub(super) fn record(dir: &Path, base: Option<&Path>, pid: u32) -> Option<PathBuf> {
    let (start, _) = start_time(pid)?;
    let me = std::process::id();
    let (parent_start, _) = start_time(me)?;
    let record = Record { pid, start, parent: me, parent_start };
    // Made again if it was removed during the run.
    prepare(dir, base).ok()?;
    let path = dir.join(pid.to_string());
    let create = || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
    };
    // A record left under this pid (a reused one) is replaced; whatever it is, only its
    // name is removed.
    let mut file = create().or_else(|_| fs::remove_file(&path).and_then(|()| create())).ok()?;
    file.write_all(&serde_json::to_vec(&record).ok()?).ok()?;
    Some(path)
}

/// Report the leftovers recorded in `dir`, and delete the records of workers that are
/// gone. Only files named by a number are looked at, and at most 4 KiB of each is read.
pub(super) fn scan(dir: &Path, base: Option<&Path>) -> Vec<Leftover> {
    if !real_dir(dir, base) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pgid) = path.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok()) else {
            continue;
        };
        // Not through a symlink, not blocking on a FIFO, and only a regular file.
        let opened = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path);
        let Ok(file) = opened else {
            continue;
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(4096).read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
            continue;
        };
        if record.pid != pgid || alive(record.parent, record.parent_start) {
            continue;
        }
        if alive(record.pid, record.start) {
            found.push(Leftover { pid: record.pid, parent: record.parent, record: path });
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    found.sort_by_key(|l| l.pid);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_of_live_parents_stay_and_of_dead_workers_go() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let (start, exited) = start_time(me).unwrap();
        assert!(!exited);
        let write = |name: &str, record: &Record| {
            fs::write(dir.path().join(name), serde_json::to_vec(record).unwrap()).unwrap();
        };
        // Our own worker (live parent): left alone, not reported.
        write(&me.to_string(), &Record { pid: me, start, parent: me, parent_start: start });
        // A gone parent and a live "worker" (this process stands in for it): reported.
        let ours = Record { pid: me, start, parent: u32::MAX, parent_start: 1 };
        // A gone parent and a pid whose start time differs (a reused pid): deleted.
        let reused = Record { pid: me, start: start + 1, parent: u32::MAX, parent_start: 1 };
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join(me.to_string()), serde_json::to_vec(&ours).unwrap()).unwrap();
        assert_eq!(scan(&other, Some(dir.path())).len(), 1);
        assert!(other.join(me.to_string()).exists(), "a leftover is reported, not removed");
        fs::write(other.join(me.to_string()), serde_json::to_vec(&reused).unwrap()).unwrap();
        assert!(scan(&other, Some(dir.path())).is_empty());
        assert!(!other.join(me.to_string()).exists());
        assert!(scan(dir.path(), Some(dir.path())).is_empty());
        assert!(dir.path().join(me.to_string()).exists());
        // A record under another name than its pid, or unreadable: ignored.
        write("1", &ours);
        fs::write(dir.path().join("2"), b"not json").unwrap();
        assert!(scan(dir.path(), Some(dir.path())).is_empty());
    }

    #[test]
    fn exited_processes_are_zombies_or_being_reaped() {
        let line =
            |state: &str| format!("42 (a) b) {state} 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0");
        assert_eq!(parse_stat(&line("S")), Some((777, false)));
        assert_eq!(parse_stat(&line("R")), Some((777, false)));
        for exited in ["Z", "X", "x"] {
            assert_eq!(parse_stat(&line(exited)), Some((777, true)), "{exited}");
        }
        assert_eq!(parse_stat("42 (no close"), None);
    }

    #[test]
    fn records_are_not_written_or_read_through_links_or_fifos() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"keep").unwrap();
        let records = dir.path().join("records");
        fs::create_dir(&records).unwrap();
        // A planted link under the next pid's name: replaced by a record, the victim kept.
        std::os::unix::fs::symlink(&victim, records.join(me.to_string())).unwrap();
        let path = record(&records, Some(dir.path()), me).expect("a record");
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        // A FIFO under a pid's name does not block the scan.
        let fifo = records.join("1");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if made.is_ok_and(|s| s.success()) {
            assert!(scan(&records, Some(dir.path())).is_empty());
        }
        // A state directory that is a link is not used.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&records, &link).unwrap();
        assert!(record(&link, Some(dir.path()), me).is_none());
        assert!(scan(&link, Some(dir.path())).is_empty());
    }

    #[test]
    fn the_state_directory_is_not_made_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        // Missing components are made.
        let nested = base.join("a/b/workers");
        assert_eq!(prepare(&nested, Some(base)), Ok(()));
        assert!(nested.is_dir());
        // A planted link above it: refused, and nothing is made through it.
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), base.join("planted")).unwrap();
        let refused = prepare(&base.join("planted/workers"), Some(base)).unwrap_err();
        assert!(refused.ends_with("planted is a symlink"), "{refused}");
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        // A file where a directory should be: refused, and said so.
        fs::write(base.join("file"), b"").unwrap();
        let refused = prepare(&base.join("file/workers"), Some(base)).unwrap_err();
        assert!(refused.ends_with("file is not a directory"), "{refused}");
        // An absolute directory the spec chose is used through its links.
        assert_eq!(prepare(&base.join("planted/workers"), None), Ok(()));
        assert!(elsewhere.path().join("workers").is_dir());
        // A record whose directory was removed makes it again.
        fs::remove_dir_all(&nested).unwrap();
        assert!(record(&nested, Some(base), std::process::id()).is_some());
    }
}
