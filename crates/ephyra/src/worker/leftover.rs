// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! Records of live workers, so that a later run can report a worker that outlived the
//! process that started it. Leftovers are reported, never signalled.
//!
//! Each live worker has a file `<state dir>/<pgid>` holding its pid and start time and
//! its parent's. A record whose parent is gone is a leftover while its worker's process
//! group has a live process: the worker itself, with the recorded start time, or what it
//! started in its group. Once the whole group is gone, or the worker's pid was reused,
//! the record is deleted. A record whose parent is still alive belongs to a running
//! process (this one, or a concurrent run) and is left alone. Nothing is deleted by age.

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
    /// The worker's pid, which is also its process-group id. The worker itself may be
    /// gone while other processes of its group (its children) live on.
    pub pid: u32,
    /// The pid of the process that started it, now gone.
    pub parent: u32,
    /// The record that names it.
    pub record: PathBuf,
    /// The live processes of its process group, the worker first if it is one of them.
    /// Found by group id and start time: when the worker is gone, a later group that
    /// reused its pid and whose own leader also exited would be listed too, so check a
    /// process before acting on it.
    pub members: Vec<u32>,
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
    stat(pid).map(|s| (s.start, s.exited))
}

/// What `/proc/<pid>/stat` says of a process.
#[derive(Debug, PartialEq, Eq)]
struct Stat {
    exited: bool,
    pgrp: u32,
    start: u64,
}

fn stat(pid: u32) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(stat: &str) -> Option<Stat> {
    // The command name, field 2, is in parentheses and may hold anything.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let exited = matches!(fields.next()?, "Z" | "X" | "x");
    let pgrp = fields.nth(1)?.parse().ok()?;
    let start = fields.nth(16)?.parse().ok()?;
    Some(Stat { exited, pgrp, start })
}

/// The live processes of process group `pgid` that started no earlier than `since`, the
/// worker's start: a group id is not reused while any process of the group lives.
pub(super) fn members(pgid: u32, since: u64) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found: Vec<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| stat(pid).is_some_and(|s| !s.exited && s.pgrp == pgid && s.start >= since))
        .collect();
    found.sort_unstable();
    found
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

/// Write the record of worker `pid` in `dir`: its path and the worker's start time, or
/// why not. A worker without a record
/// is still torn down; only the leftover report misses it. The file is created anew,
/// never opened through a symlink or onto a FIFO.
pub(super) fn record(dir: &Path, base: Option<&Path>, pid: u32) -> Result<(PathBuf, u64), String> {
    let gone = || "it is gone already".to_string();
    let (start, _) = start_time(pid).ok_or_else(gone)?;
    let me = std::process::id();
    let (parent_start, _) = start_time(me).ok_or("this process has no /proc entry")?;
    let record = Record { pid, start, parent: me, parent_start };
    // Made again if it was removed during the run.
    prepare(dir, base)?;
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
    let written = create()
        .or_else(|error| {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            fs::remove_file(&path).and_then(|()| create())
        })
        .and_then(|mut file| file.write_all(&serde_json::to_vec(&record)?));
    written.map_err(|error| format!("{}: {error}", path.display()))?;
    Ok((path, start))
}

/// Report the leftovers recorded in `dir`, and delete the records of workers whose whole
/// process group is gone. Only files named by a number are looked at, and at most 4 KiB
/// of each is read.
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
        // The worker, or what it started in its group, may outlive it.
        let others = || members(record.pid, record.start).into_iter().filter(|&p| p != record.pid);
        let members: Vec<u32> = match start_time(record.pid) {
            // Its pid was reused (by a live process or a zombie): a group id is not
            // reused while its group lives, so the group is gone.
            Some((start, _)) if start != record.start => Vec::new(),
            // The worker lives on, with the processes of its group.
            Some((_, false)) => std::iter::once(record.pid).chain(others()).collect(),
            // Gone, or a zombie: what it started in its group may live on.
            _ => others().collect(),
        };
        if members.is_empty() {
            let _ = fs::remove_file(&path);
        } else {
            found.push(Leftover { pid: record.pid, parent: record.parent, record: path, members });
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
            |state: &str| format!("42 (a) b) {state} 1 9 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0");
        let stat = |exited| Some(Stat { exited, pgrp: 9, start: 777 });
        assert_eq!(parse_stat(&line("S")), stat(false));
        assert_eq!(parse_stat(&line("R")), stat(false));
        for exited in ["Z", "X", "x"] {
            assert_eq!(parse_stat(&line(exited)), stat(true), "{exited}");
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
        let (path, _) = record(&records, Some(dir.path()), me).expect("a record");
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
        assert!(record(&link, Some(dir.path()), me).is_err());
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
        assert!(record(&nested, Some(base), std::process::id()).is_ok());
    }

    #[test]
    fn a_group_whose_worker_is_gone_is_still_a_leftover() {
        use std::{
            io::Write as _,
            os::unix::process::CommandExt,
            process::{
                Command,
                Stdio,
            },
        };
        // A "worker" in its own group, which exits when told, and another process of
        // that group, started by this test while the leader lives: it stays this test's
        // unreaped child until the end, so it holds the group id the whole time.
        let mut leader = Command::new("sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = leader.id();
        let (start, _) = start_time(pgid).unwrap();
        let mut member =
            Command::new("sleep").arg("30").process_group(pgid as i32).spawn().unwrap();
        leader.stdin.take().unwrap().write_all(b"go\n").unwrap();
        leader.wait().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gone_parent = Record { pid: pgid, start, parent: u32::MAX, parent_start: 1 };
        fs::write(dir.path().join(pgid.to_string()), serde_json::to_vec(&gone_parent).unwrap())
            .unwrap();
        let found = scan(dir.path(), Some(dir.path()));
        // Torn down by the group id this test recorded, while `member`, its unreaped
        // child, holds it; then reaped.
        super::super::sys::kill_group(pgid);
        member.wait().unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pid, pgid);
        assert_eq!(found[0].members, vec![member.id()], "{found:?}");
        assert!(dir.path().join(pgid.to_string()).exists(), "a leftover is reported, not removed");
    }
}
