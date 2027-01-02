//! Noticing that the avatar's files changed, however they did: through the
//! app, by hand or by the workspace's sync.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc::WeakUnboundedSender;
use tokio::sync::watch::Receiver;
use tokio::time::{Instant, sleep};

use super::Command;
use crate::avatar_store::is_transient;

/// How often the files are looked at, and how long they must be still: one
/// that is being copied is not read half.
const STILL: Duration = Duration::from_secs(1);

/// The size and time of every file.
pub(super) type Snapshot = BTreeMap<PathBuf, (u64, SystemTime)>;

/// The files under `dir`. What cannot be read is left out, as if it were not
/// there.
pub(super) fn snapshot(dir: &Path) -> Snapshot {
    let mut seen = Snapshot::new();
    collect(dir, &mut seen);
    seen
}

fn collect(dir: &Path, seen: &mut Snapshot) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if is_transient(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect(&entry.path(), seen);
        } else if let Ok(meta) = entry.metadata() {
            let time = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            seen.insert(entry.path(), (meta.len(), time));
        }
    }
}

/// Tells a change that is over from one that is going on.
#[derive(Default)]
pub(super) struct Watch {
    known: Option<Snapshot>,
    /// What differs from `known`, and since when it is like this.
    new: Option<(Snapshot, Duration)>,
}

impl Watch {
    /// Whether the files have changed since this last said so, and are still
    /// now. The first look only learns what there is.
    pub fn look(&mut self, seen: Snapshot, now: Duration) -> bool {
        let Some(known) = &self.known else {
            self.known = Some(seen);
            return false;
        };
        if *known == seen {
            self.new = None;
            return false;
        }
        match &self.new {
            Some((new, since)) if *new == seen => {
                if now.saturating_sub(*since) < STILL {
                    return false;
                }
                self.known = Some(seen);
                self.new = None;
                true
            }
            _ => {
                self.new = Some((seen, now));
                false
            }
        }
    }
}

/// Have the hub load the avatar again whenever its files change while
/// somebody is `watched`, and when they changed since.
pub(super) async fn follow(
    dir: PathBuf,
    mut watched: Receiver<bool>,
    hub: WeakUnboundedSender<Command>,
) {
    let start = Instant::now();
    let mut watch = Watch::default();
    while watched.wait_for(|watched| *watched).await.is_ok() {
        let dir = dir.clone();
        let Ok(seen) = tokio::task::spawn_blocking(move || snapshot(&dir)).await else {
            return;
        };
        if watch.look(seen, start.elapsed()) {
            let Some(hub) = hub.upgrade() else {
                return;
            };
            let _ = hub.send(Command::Reload);
        }
        sleep(STILL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A tree of one file of this size.
    fn tree(size: u64) -> Snapshot {
        [(PathBuf::from("a.vrm"), (size, SystemTime::UNIX_EPOCH))].into()
    }

    #[test]
    fn a_change_counts_once_it_is_still_for_1_s() {
        let mut watch = Watch::default();
        assert!(!watch.look(tree(1), ms(0)));
        assert!(!watch.look(tree(2), ms(1000)));
        assert!(!watch.look(tree(2), ms(1900)));
        assert!(watch.look(tree(2), ms(2000)));
        assert!(!watch.look(tree(2), ms(5000)));
    }

    #[test]
    fn a_growing_file_is_waited_for() {
        let mut watch = Watch::default();
        watch.look(tree(1), ms(0));
        for n in 2..20 {
            assert!(!watch.look(tree(n), ms(n * 1000)));
        }
        assert!(watch.look(tree(19), ms(20_000)));
    }

    #[test]
    fn an_unchanged_tree_never_counts() {
        let mut watch = Watch::default();
        for n in 0..5 {
            assert!(!watch.look(tree(1), ms(n * 1000)));
        }
        // There and back again.
        assert!(!watch.look(tree(2), ms(6000)));
        assert!(!watch.look(tree(1), ms(7000)));
        assert!(!watch.look(tree(1), ms(9000)));
    }

    #[test]
    fn a_missing_folder_is_an_empty_tree() {
        let dir = tempfile::tempdir().unwrap();
        assert!(snapshot(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn hidden_and_uploading_names_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["vrm/a.vrm", "vrm/.a.vrm.uploading", ".git/a", "b.uploading"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "abc").unwrap();
        }
        let seen = snapshot(dir.path());
        let names: Vec<_> = seen.keys().cloned().collect();
        assert_eq!(names, [dir.path().join("vrm").join("a.vrm")]);
        assert_eq!(seen[&names[0]].0, 3);
    }
}
