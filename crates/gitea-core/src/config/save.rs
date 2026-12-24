//! Saving a file of the configuration that another gea may be saving at the same time.
//!
//! Each run reads the files once, at its start, and may ask a question or a server before it saves
//! what it changed. Writing back what it read would undo everything saved in between. So a save
//! takes the file's lock, reads the file again and applies to it only what this run changed: what
//! differs between the file as it was read (`base`) and as this run has it now (`ours`), applied to
//! the file as it is (`theirs`). The lock is held for that alone, never across a prompt or a
//! request.

use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use toml::{Table, Value};

use crate::error::{Result, local_failure};

/// How long a save waits for another one, which takes milliseconds.
pub(super) const PATIENCE: Duration = Duration::from_secs(5);

/// A file's locks, until dropped; none where there can be none.
#[derive(Debug)]
pub(super) struct Lock(#[allow(dead_code, reason = "held, never read")] Vec<File>);

/// The file whose lock stands for `path`'s, which is `target` once its links are followed.
/// `path` itself is replaced by every save, and a lock on it would be one on a file that is gone.
///
/// Beside `path`: in gea's own directory, never beside a link's target (a dotfiles repository,
/// which would be left a stray file). Named for the file `path` leads to (its full path, read
/// whole), link or not, so a file and every link to it in that directory take one lock.
fn lock_file(path: &Path, target: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let whole = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let digest = Sha256::digest(whole.as_os_str().as_encoded_bytes());
    let key: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{key}.lock"))
}

/// The lock an older gea took, `.NAME.lock` beside the file a path leads to, and whether it may
/// be made: beside a file in gea's own directory it is, so a gea of each version waits for the
/// other; beside a link's target it is taken only where an older gea made it already, never
/// made there.
fn older_lock_file(path: &Path, target: &Path) -> (PathBuf, bool) {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    (target.with_file_name(format!(".{name}.lock")), path == target)
}

/// Takes the locks for `path` ([`lock_file`], and [`older_lock_file`]), waiting up to `patience`
/// for whoever has either.
///
/// Where one cannot be taken at all (no locks on this file system, a directory that cannot be
/// written) the save goes on without it: reading the file again still leaves only the moment of
/// the save itself for another to fall in.
pub(super) fn lock(path: &Path, patience: Duration) -> Result<Lock> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let target = super::through_links(path)?;
    let mut held = Vec::new();
    held.extend(take(&lock_file(path, &target), true, path, patience)?);
    let (older, may_make) = older_lock_file(path, &target);
    if may_make || older.exists() {
        held.extend(take(&older, may_make, path, patience)?);
    }
    Ok(Lock(held))
}

/// The lock file `at`, taken (made first where `make`), waiting up to `patience`; `None` where it
/// cannot be had at all.
fn take(at: &Path, make: bool, path: &Path, patience: Duration) -> Result<Option<File>> {
    let mut options = File::options();
    options.read(true).write(true).create(make).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let Ok(mut file) = options.open(at) else { return Ok(None) };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => {
                // For whoever waits in vain, and of no other use: failing to say it is nothing.
                let _ = file.set_len(0).and_then(|()| write!(file, "{}", std::process::id()));
                return Ok(Some(file));
            }
            Err(TryLockError::Error(_)) => return Ok(None),
            Err(TryLockError::WouldBlock) if started.elapsed() < patience => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                let mut holder = String::new();
                let _ = file.read_to_string(&mut holder);
                let holder = match holder.trim().parse::<u32>() {
                    Ok(pid) => format!("process {pid}, another gea,"),
                    Err(_) => "another gea".to_owned(),
                };
                return Err(local_failure(
                    &format!("could not save {}", path.display()),
                    format!(
                        "{holder} has been saving it for {} s; nothing was saved. Stop that one \
                         if it hangs, and run this again",
                        patience.as_secs()
                    ),
                ));
            }
        }
    }
}

/// `theirs` with what this run changed between `base` and `ours`, and the hosts and logins the
/// change was about that `theirs` no longer has. Those stay gone: another gea logged them out.
pub(super) fn merged(base: &Table, ours: &Table, theirs: Table) -> (Table, Vec<String>) {
    let mut gone = Vec::new();
    let merged = tables(base, ours, theirs, "", &mut gone);
    (merged, gone)
}

fn tables(
    base: &Table,
    ours: &Table,
    mut theirs: Table,
    within: &str,
    gone: &mut Vec<String>,
) -> Table {
    for key in base.keys().chain(ours.keys().filter(|k| !base.contains_key(*k))) {
        let had = theirs.remove(key);
        if let Some(value) = one(base.get(key), ours.get(key), had, within, gone) {
            theirs.insert(key.clone(), value);
        }
    }
    theirs
}

/// One value, under any key: what this run has where it changed it, else what is there.
fn one(
    base: Option<&Value>,
    ours: Option<&Value>,
    theirs: Option<Value>,
    within: &str,
    gone: &mut Vec<String>,
) -> Option<Value> {
    if ours == base {
        return theirs;
    }
    let Some(ours) = ours else {
        return match (base, theirs?) {
            // A list left empty is not written at all.
            (Some(Value::Array(base)), Value::Array(theirs)) if named(base) && named(&theirs) => {
                let left = entries(base, &[], theirs, within, gone);
                (!left.is_empty()).then_some(Value::Array(left))
            }
            (base, theirs) => left(base, theirs),
        };
    };
    match (ours, theirs) {
        (Value::Table(ours), None) => {
            let base = base.and_then(Value::as_table);
            let merged = tables(base.unwrap_or(&Table::new()), ours, Table::new(), within, gone);
            Some(Value::Table(merged))
        }
        (Value::Table(ours), Some(Value::Table(theirs))) => {
            let base = base.and_then(Value::as_table);
            Some(Value::Table(tables(base.unwrap_or(&Table::new()), ours, theirs, within, gone)))
        }
        (Value::Array(ours), Some(Value::Array(theirs))) if named(ours) && named(&theirs) => {
            let base = base.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            Some(Value::Array(entries(base, ours, theirs, within, gone)))
        }
        (Value::Array(ours), None) if named(ours) => {
            let base = base.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            Some(Value::Array(entries(base, ours, Vec::new(), within, gone)))
        }
        _ => Some(ours.clone()),
    }
}

/// What is left of a value this run removed: a host another gea has logged in to meanwhile keeps
/// that login; a table (a host's headers, left empty and so not written) keeps what another gea
/// added to it, every key the file as read did not have. A plain value this run removed stays
/// removed.
fn left(base: Option<&Value>, mut theirs: Value) -> Option<Value> {
    if name(&theirs).is_none()
        && let Value::Table(table) = &mut theirs
    {
        let before = base.and_then(Value::as_table);
        table.retain(|k, _| before.is_none_or(|b| !b.contains_key(k)));
        return (!table.is_empty()).then_some(theirs);
    }
    let logins = |v: &Value| v.get("logins").and_then(Value::as_array).cloned().unwrap_or_default();
    let before = base.map(&logins).unwrap_or_default();
    let mut since = logins(&theirs);
    since.retain(|l| !before.iter().any(|b| name(b) == name(l)));
    if since.is_empty() {
        return None;
    }
    theirs.as_table_mut()?.insert("logins".to_owned(), Value::Array(since));
    Some(theirs)
}

/// What an entry of `[[hosts]]` or `[[hosts.logins]]` is called.
fn name(entry: &Value) -> Option<&str> {
    entry.get("name").or_else(|| entry.get("user"))?.as_str()
}

fn named(entries: &[Value]) -> bool {
    entries.iter().all(|e| name(e).is_some())
}

/// The entry of `entries` that is the `nth` of its name: a file edited by hand can have two.
fn nth<'a>(entries: &'a [Value], called: &str, nth: usize) -> Option<&'a Value> {
    entries.iter().filter(|e| name(e) == Some(called)).nth(nth)
}

fn entries(
    base: &[Value],
    ours: &[Value],
    theirs: Vec<Value>,
    within: &str,
    gone: &mut Vec<String>,
) -> Vec<Value> {
    // Each entry's name, and how many of that name come before it.
    let ids = |of: &[Value]| -> Vec<(String, usize)> {
        let names: Vec<&str> = of.iter().filter_map(name).collect();
        let before = |i: usize| names[..i].iter().filter(|n| **n == names[i]).count();
        (0..names.len()).map(|i| (names[i].to_owned(), before(i))).collect()
    };
    let label = |called: &str| match within {
        "" => called.to_owned(),
        host => format!("{called} on {host}"),
    };
    let there = ids(&theirs);
    let mut out: Vec<Value> = Vec::new();
    for (value, (called, n)) in theirs.into_iter().zip(&there) {
        let (b, o) = (nth(base, called, *n), nth(ours, called, *n));
        out.extend(one(b, o, Some(value), called, gone));
    }
    for (value, id) in ours.iter().zip(ids(ours)).filter(|(_, id)| !there.contains(id)) {
        match nth(base, &id.0, id.1) {
            None => out.push(value.clone()),
            Some(before) if before == value => {}
            Some(_) => gone.push(label(&id.0)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        toml::from_str(text).unwrap()
    }

    /// Bug this prevents: a save putting back what another gea saved since this one started, for
    /// every kind of change: a value set, one removed, an alias, a host's setting, a login.
    #[test]
    fn a_save_changes_only_what_this_run_changed() {
        let base = "pager = \"less\"\neditor = \"vi\"\n[aliases]\na = \"pr list\"\n";
        let host = |more: &str| {
            format!("[[hosts]]\nname = \"h\"\n{more}[[hosts.logins]]\nuser = \"ada\"\n")
        };
        let cases = [
            (base.to_owned(), "editor = \"hx\"\n[aliases]\na = \"pr list\"\nb = \"issue list\"\n"
                .to_owned(), format!("{base}c = \"repo view\"\n"),
                "editor = \"hx\"\n[aliases]\na = \"pr list\"\nb = \"issue list\"\nc = \"repo view\"\n".to_owned()),
            // A section that is not there any more takes the one key that was set in it.
            ("[hosts.h]\npager = \"cat\"\n".to_owned(), "[hosts.h]\npager = \"cat\"\ncolor = \"never\"\n".to_owned(),
                String::new(), "[hosts.h]\ncolor = \"never\"\n".to_owned()),
            (host(""), host("ca_file = \"/ca\"\n"), host("ssh_host = \"x\"\n[hosts.headers]\nx-a = \"b\"\n"),
                host("ca_file = \"/ca\"\nssh_host = \"x\"\n[hosts.headers]\nx-a = \"b\"\n")),
            (host(""), format!("{}[[hosts]]\nname = \"i\"\n", host("")),
                format!("{}[[hosts.logins]]\nuser = \"bob\"\n", host("")),
                format!("{}[[hosts.logins]]\nuser = \"bob\"\n[[hosts]]\nname = \"i\"\n", host(""))),
            // Logged out of the only login here, while another was made there.
            (host(""), String::new(), format!("{}[[hosts.logins]]\nuser = \"bob\"\n", host("")),
                "[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"bob\"\n".to_owned()),
            // And while its token was renewed there.
            (host(""), String::new(), format!("{}token = \"new\"\n", host("")), String::new()),
        ];
        for (base, ours, theirs, want) in cases {
            let (got, gone) = merged(&table(&base), &table(&ours), table(&theirs));
            assert_eq!(got, table(&want), "{ours}\nonto\n{theirs}");
            assert!(gone.is_empty(), "{gone:?}");
        }
    }

    /// Bug this prevents: a login coming back, token and all, because a command that was running
    /// when it was logged out saved something about it.
    #[test]
    fn what_was_logged_out_meanwhile_stays_out_and_is_named() {
        let base = table("[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"ada\"\n");
        let ours = table(
            "[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"ada\"\ntoken = \"renewed\"\n",
        );
        let (got, gone) = merged(&base, &ours, Table::new());
        assert_eq!(gone, ["h"]);
        assert_eq!(got.get("hosts"), Some(&Value::Array(Vec::new())));
        let theirs = table("[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"bob\"\n");
        let (got, gone) = merged(&base, &ours, theirs.clone());
        assert_eq!((got, gone), (theirs, vec!["ada on h".to_owned()]));
    }

    /// Bug this prevents: a save that waits for ever behind one that hangs, or says nothing of
    /// who that is; or none at all where the file system has no locks.
    #[test]
    fn a_lock_is_waited_for_and_its_holder_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let held = lock(&path, PATIENCE).unwrap();
        assert!(!held.0.is_empty());
        let e = lock(&path, Duration::ZERO).unwrap_err();
        assert_eq!(e.exit_code(), 1);
        let me = format!("process {}, another gea", std::process::id());
        assert!(e.to_string().contains(&me), "{e}");
        drop(held);
        assert!(!lock(&path, Duration::ZERO).unwrap().0.is_empty());

        let none = dir.path().join("other.toml");
        std::fs::create_dir(lock_file(&none, &none)).unwrap();
        std::fs::create_dir(older_lock_file(&none, &none).0).unwrap();
        assert!(lock(&none, PATIENCE).unwrap().0.is_empty());
    }

    /// Bug this prevents: the lock of a `hosts.toml` kept as a link into a dotfiles repository
    /// left as a stray file in that repository, beside the link's target. It is kept in gea's
    /// own directory, beside the link, under a name the target decides, so two links to one
    /// file there share it.
    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_locked_beside_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let (config, dotfiles) = (dir.path().join("gea"), dir.path().join("dotfiles"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("hosts.toml");
        std::fs::write(&target, "").unwrap();
        let (link, again) = (config.join("hosts.toml"), config.join("hosts-again.toml"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::os::unix::fs::symlink(&target, &again).unwrap();
        let held = lock(&link, PATIENCE).unwrap();
        assert!(!held.0.is_empty());
        let left: Vec<_> =
            std::fs::read_dir(&dotfiles).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from("hosts.toml")], "{left:?}");
        assert!(lock(&again, Duration::ZERO).is_err(), "two links to one file share a lock");
    }

    /// Bug this prevents: a file and a link to it in gea's directory locked apart, the file by
    /// its own name and the link by its target's, so two gea saving through each did not wait for
    /// each other. The lock is named for the file a path leads to, link or not; an older gea's
    /// `.NAME.lock` beside a file is taken too, so a gea of each version waits for the other.
    #[cfg(unix)]
    #[test]
    fn a_file_and_a_link_to_it_share_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hosts.toml");
        std::fs::write(&file, "").unwrap();
        let link = dir.path().join("hosts-link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let held = lock(&file, PATIENCE).unwrap();
        assert!(lock(&link, Duration::ZERO).is_err(), "the link waits for the file's lock");
        drop(held);
        // An older gea holding its lock beside the file.
        let older = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join(".hosts.toml.lock"))
            .unwrap();
        older.lock().unwrap();
        assert!(lock(&file, Duration::ZERO).is_err(), "an older gea's lock is waited for");
    }
}
