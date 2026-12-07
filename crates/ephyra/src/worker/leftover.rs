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
    io::Read,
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

/// The start time of `pid` in clock ticks since boot, and whether it is a zombie:
/// fields 22 and 3 of `/proc/<pid>/stat`. `None` once the process is gone.
pub(super) fn start_time(pid: u32) -> Option<(u64, bool)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, field 2, is in parentheses and may hold anything.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let zombie = fields.next()? == "Z";
    let start = fields.nth(18)?.parse().ok()?;
    Some((start, zombie))
}

/// Whether `pid` is a live (not zombie) process that started at `start`.
fn alive(pid: u32, start: u64) -> bool {
    start_time(pid) == Some((start, false))
}

/// Write the record of worker `pid`; its path, if that worked. A worker without a record
/// is still torn down; only the leftover report misses it.
pub(super) fn record(dir: &Path, pid: u32) -> Option<PathBuf> {
    let (start, _) = start_time(pid)?;
    let me = std::process::id();
    let (parent_start, _) = start_time(me)?;
    let record = Record { pid, start, parent: me, parent_start };
    fs::create_dir_all(dir).ok()?;
    let path = dir.join(pid.to_string());
    fs::write(&path, serde_json::to_vec(&record).ok()?).ok()?;
    Some(path)
}

/// Report the leftovers recorded in `dir`, and delete the records of workers that are
/// gone. Only files named by a number are looked at, and at most 4 KiB of each is read.
pub(super) fn scan(dir: &Path) -> Vec<Leftover> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pgid) = path.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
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
        let (start, zombie) = start_time(me).unwrap();
        assert!(!zombie);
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
        assert_eq!(scan(&other).len(), 1);
        assert!(other.join(me.to_string()).exists(), "a leftover is reported, not removed");
        fs::write(other.join(me.to_string()), serde_json::to_vec(&reused).unwrap()).unwrap();
        assert!(scan(&other).is_empty());
        assert!(!other.join(me.to_string()).exists());
        assert!(scan(dir.path()).is_empty());
        assert!(dir.path().join(me.to_string()).exists());
        // A record under another name than its pid, or unreadable: ignored.
        write("1", &ours);
        fs::write(dir.path().join("2"), b"not json").unwrap();
        assert!(scan(dir.path()).is_empty());
    }
}
