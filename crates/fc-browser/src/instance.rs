//! Ownership of containers, and sweeping of the ones a killed process left behind.
//!
//! Each process holds an OS lock on its own file for as long as it lives, and labels every
//! container and network it creates with that file. The lock is released by the kernel however
//! the process ends, so a container is stale exactly when its owner's lock can be taken.
//! Containers of another host (a shared or remote runtime) or without the label are never
//! touched.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::isolation::run;

const LOCK_LABEL: &str = "ferrocrawl.lock";
const HOST_LABEL: &str = "ferrocrawl.host";
/// How long a dead process's lock file is kept after its death was noticed. Its containers can
/// only be recognized by that file, and some may still be appearing or not yet be listed.
const KEEP_DEAD_LOCK: Duration = Duration::from_secs(600);

#[derive(Debug)]
struct Owner {
    path: PathBuf,
    host: String,
    _file: File,
}

fn directory() -> PathBuf {
    let user = std::env::var("USER").unwrap_or_default();
    let user: String = user.chars().filter(char::is_ascii_alphanumeric).collect();
    std::env::temp_dir().join(format!("ferrocrawl-{user}"))
}

fn acquire(dir: &Path) -> std::io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{:016x}.lock", rand::random::<u64>()));
    let file = File::create_new(&path)?;
    file.try_lock().map_err(|e| match e {
        TryLockError::Error(e) => e,
        TryLockError::WouldBlock => std::io::ErrorKind::WouldBlock.into(),
    })?;
    // A sweeper may have taken the new file for a dead process's before it was locked.
    file.set_len(0)?;
    Ok((path, file))
}

fn owner() -> Option<&'static Owner> {
    static OWNER: OnceLock<Option<Owner>> = OnceLock::new();
    OWNER
        .get_or_init(|| {
            let host = std::process::Command::new("hostname").output().ok()?;
            let host = String::from_utf8_lossy(&host.stdout).trim().to_string();
            match acquire(&directory()) {
                Ok((path, file)) if !host.is_empty() => Some(Owner {
                    path,
                    host,
                    _file: file,
                }),
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!(error = %e, "no instance lock; containers left by a crash \
                        will not be swept");
                    None
                }
            }
        })
        .as_ref()
}

/// The `--label` arguments for everything this process creates with `instance` as its stack.
#[must_use]
pub fn label_args(instance: &str) -> Vec<String> {
    let mut args = vec!["--label".into(), format!("ferrocrawl.instance={instance}")];
    if let Some(owner) = owner() {
        args.extend([
            "--label".into(),
            format!("{LOCK_LABEL}={}", owner.path.display()),
            "--label".into(),
            format!("{HOST_LABEL}={}", owner.host),
        ]);
    }
    args
}

/// Whether the process that held `lock` is gone. A missing file proves nothing (a temp-file
/// cleaner may have removed it), so it counts as alive.
fn owner_is_gone(lock: &Path) -> bool {
    match File::open(lock) {
        Ok(file) => file.try_lock().is_ok(),
        Err(_) => false,
    }
}

/// Forget lock files of processes whose death was noticed long enough ago, except the `needed`
/// ones, and note the deaths of others.
fn forget_dead_locks(dir: &Path, needed: &BTreeSet<PathBuf>, now: SystemTime) {
    for path in std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
    {
        if path.extension().is_none_or(|e| e != "lock") || !owner_is_gone(&path) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 {
            // Its time of change is when the death was noticed.
            let _ = std::fs::write(&path, "dead");
        } else if !needed.contains(&path)
            && meta.modified().is_ok_and(|noticed| {
                now.duration_since(noticed)
                    .is_ok_and(|age| age > KEEP_DEAD_LOCK)
            })
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// How to list, inspect and remove one kind of runtime object.
struct Kind {
    list: &'static [&'static str],
    inspect: &'static [&'static str],
    labels: &'static str,
    remove: &'static [&'static str],
}

const CONTAINERS: Kind = Kind {
    list: &["ps", "-aq", "--no-trunc", "--filter"],
    inspect: &["inspect", "--format"],
    labels: ".Config.Labels",
    remove: &["rm", "-f"],
};

const NETWORKS: Kind = Kind {
    list: &["network", "ls", "-q", "--no-trunc", "--filter"],
    inspect: &["network", "inspect", "--format"],
    labels: ".Labels",
    remove: &["network", "rm"],
};

const VOLUMES: Kind = Kind {
    list: &["volume", "ls", "-q", "--filter"],
    inspect: &["volume", "inspect", "--format"],
    labels: ".Labels",
    remove: &["volume", "rm", "-f"],
};

/// Remove containers, networks and volumes left by ferrocrawl processes that no longer exist on this
/// host. Returns how many were removed.
pub async fn sweep_stale(runtime: &str) -> usize {
    let Some(me) = owner() else { return 0 };
    let mut removed = 0;
    let filter = format!("label={LOCK_LABEL}");
    let mut gone: BTreeMap<PathBuf, bool> = BTreeMap::new();
    // Without a complete listing, any lock file may still be needed.
    let mut complete = true;
    // Containers first: a network or volume can't be removed while one uses it.
    for Kind {
        list,
        inspect,
        labels,
        remove,
    } in [CONTAINERS, NETWORKS, VOLUMES]
    {
        let mut args = list.to_vec();
        args.push(&filter);
        let Ok(ids) = run(runtime, &args).await else {
            complete = false;
            continue;
        };
        for id in ids.lines().map(str::trim).filter(|id| !id.is_empty()) {
            let format = format!(
                "{{{{index {labels} \"{LOCK_LABEL}\"}}}}\t{{{{index {labels} \"{HOST_LABEL}\"}}}}"
            );
            let mut args = inspect.to_vec();
            args.extend([format.as_str(), id]);
            let Ok(text) = run(runtime, &args).await else {
                complete = false;
                continue;
            };
            let Some((lock, host)) = text.split_once('\t') else {
                continue;
            };
            let lock = PathBuf::from(lock);
            if host != me.host || lock == me.path {
                continue;
            }
            let stale = *gone
                .entry(lock.clone())
                .or_insert_with(|| owner_is_gone(&lock));
            if stale {
                let mut args = remove.to_vec();
                args.push(id);
                if run(runtime, &args).await.is_ok() {
                    removed += 1;
                }
            }
        }
    }
    if complete {
        let needed = gone.into_keys().collect();
        forget_dead_locks(&directory(), &needed, SystemTime::now());
    }
    if removed > 0 {
        tracing::info!(removed, "removed containers left by an earlier process");
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_free_only_once_its_holder_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (path, file) = acquire(dir.path()).unwrap();
        assert!(!owner_is_gone(&path), "held");
        drop(file);
        assert!(owner_is_gone(&path), "released");
        std::fs::remove_file(&path).unwrap();
        assert!(!owner_is_gone(&path), "a missing file proves nothing");
    }

    #[test]
    fn a_dead_lock_is_kept_until_nothing_can_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let (live, _held) = acquire(dir.path()).unwrap();
        let (dead, file) = acquire(dir.path()).unwrap();
        let (needed, other) = acquire(dir.path()).unwrap();
        drop((file, other));
        let keep = BTreeSet::from([needed.clone()]);
        let now = SystemTime::now();
        let long_after = now + KEEP_DEAD_LOCK + Duration::from_secs(60);
        // The first sweep only notes the death, however old the file is.
        forget_dead_locks(dir.path(), &keep, long_after);
        assert!(dead.exists());
        forget_dead_locks(dir.path(), &keep, now);
        assert!(dead.exists(), "its containers may not be listed yet");
        forget_dead_locks(dir.path(), &keep, long_after);
        assert!(!dead.exists());
        assert!(needed.exists() && live.exists());
    }

    #[test]
    fn everything_created_carries_its_owner() {
        let args = label_args("abc123");
        assert_eq!(args[1], "ferrocrawl.instance=abc123");
        assert!(args[3].starts_with("ferrocrawl.lock=/"));
        assert!(args[5].starts_with("ferrocrawl.host="));
    }

    #[tokio::test]
    async fn sweeping_without_a_runtime_does_nothing() {
        assert_eq!(sweep_stale("definitely-not-a-runtime").await, 0);
    }
}
