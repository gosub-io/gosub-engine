//! Watches the system files the DNS configuration was read from (`/etc/resolv.conf`, the
//! hosts file), so a VPN or another network applies without a restart. In the browser
//! process: it reads these files for the network process too, which may not open them.
//!
//! The directory is watched, not the file. systemd-resolved and NetworkManager replace
//! `resolv.conf` instead of writing to it, and a watch on the file would stay on the old one.
//! When the file is a symlink, the directory of each link it goes through is watched too. A
//! directory that is not there is watched through its nearest ancestor that is, and the watch
//! is set again when it comes or goes.
//!
//! Only writes, creates and removes count. A read is no change: every `getaddrinfo` on the
//! machine opens the hosts file, and so does reading the configuration again.

use notify::{EventKind, EventKindMask, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The watch over the files of the current DNS configuration.
#[derive(Default)]
pub(crate) struct DnsWatch {
    plan: Plan,
    watcher: Option<notify::RecommendedWatcher>,
    /// A watched directory was removed or made, or the watcher reported an error. One removed
    /// and made again before the next update leaves the plan as it was, but its watch went
    /// with the old one.
    stale: Arc<AtomicBool>,
    /// A watch could not be set, for lack of inotify watches or the like.
    failed: bool,
}

/// The most links followed from one file: past it the chain is a loop or not worth following.
const MAX_LINKS: usize = 8;

/// The directories to watch, the paths in them that count, and which of the directories are
/// there now.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    dirs: BTreeSet<PathBuf>,
    paths: BTreeSet<PathBuf>,
    present: BTreeSet<PathBuf>,
}

impl Plan {
    fn of(files: &[PathBuf]) -> Plan {
        let mut plan = Plan::default();
        for file in files {
            // A symlink's target changes where its own path does not. A target that is not
            // there yet is watched too: it may come.
            let mut path = file.clone();
            for _ in 0..MAX_LINKS {
                // Event paths are canonical on some systems (macOS reports `/private/etc`).
                if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                    if let Ok(dir) = dir.canonicalize() {
                        plan.add(dir.join(name));
                    }
                }
                plan.add(path.clone());
                plan.add_linked_dirs(&path);
                let Ok(target) = std::fs::read_link(&path) else {
                    break;
                };
                path = match path.parent() {
                    Some(dir) => dir.join(target),
                    None => target,
                };
            }
        }
        // A directory going away takes its watch with it, and one that is not there has none:
        // the directory itself counts as a change, and so does each one on the way down from
        // the nearest ancestor that is there, which is watched instead.
        for dir in plan.dirs.clone() {
            let mut missing = dir;
            plan.paths.insert(missing.clone());
            while !missing.is_dir() {
                let Some(parent) = missing.parent() else {
                    break;
                };
                plan.dirs.insert(parent.to_path_buf());
                plan.paths.insert(parent.to_path_buf());
                missing = parent.to_path_buf();
            }
        }
        plan.present = plan.dirs.iter().filter(|dir| dir.is_dir()).cloned().collect();
        plan
    }

    /// A directory on the way to `path` that is a symlink, as `/run/current` in
    /// `/run/current/resolv.conf`: pointed elsewhere, it changes the file without touching it.
    /// Its own directory is watched for that. Not one right under the root (macOS has `/etc`
    /// as a link to `/private/etc`): watching `/` would report every change on the volume.
    /// Only the links on the path as written are followed, not links inside where those point.
    fn add_linked_dirs(&mut self, path: &Path) {
        for dir in path.ancestors().skip(1) {
            // Resolved, so `/etc/..` counts as the root too.
            let parent = dir
                .parent()
                .map(|parent| parent.canonicalize().unwrap_or(parent.to_path_buf()));
            if parent.is_none_or(|parent| parent.parent().is_none()) {
                break;
            }
            if dir.symlink_metadata().is_ok_and(|meta| meta.file_type().is_symlink()) {
                self.add(dir.to_path_buf());
            }
        }
    }

    fn add(&mut self, path: PathBuf) {
        if let Some(dir) = path.parent() {
            self.dirs.insert(dir.to_path_buf());
        }
        self.paths.insert(path);
    }
}

impl DnsWatch {
    /// Watch `files` from now on, and call `changed` when one of them is written, replaced
    /// or removed. Nothing changes when the files, their symlink targets and which of their
    /// directories are there are the same, unless a watched directory was removed or made
    /// since, or the watcher reported an error: its watch may have gone with it.
    /// Returns whether the watch changed: the files were read before it was set, so read them
    /// again to catch a change in between.
    pub(crate) fn update(&mut self, files: &[PathBuf], changed: impl Fn() + Send + Sync + 'static) -> bool {
        let plan = Plan::of(files);
        let stale = self.stale.swap(false, Ordering::AcqRel);
        if plan == self.plan && !stale && !self.failed {
            return false;
        }
        self.watcher = None;
        self.failed = false;
        if !plan.dirs.is_empty() {
            (self.watcher, self.failed) = start(&plan, changed, Arc::clone(&self.stale));
        }
        // Not kept when a watch could not be set: the next update tries again.
        self.plan = if self.failed { Plan::default() } else { plan };
        true
    }

    /// Whether a watch could not be set at the last update. Update again later to retry.
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }
}

/// What `event` means for the watch: `None` when it is about nothing watched, else whether the
/// watch has to be set again before the files are read.
fn reaction(
    event: &notify::Result<notify::Event>,
    paths: &BTreeSet<PathBuf>,
    dirs: &BTreeSet<PathBuf>,
) -> Option<bool> {
    // notify drops a watch whose directory it can no longer read, with only this error to say
    // so. On Windows a watched directory removed and made again can end that way instead of
    // with its removal.
    let Ok(event) = event else {
        return Some(true);
    };
    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    // The event queue ran over and changes were lost; it names no paths.
    if event.need_rescan() {
        return Some(true);
    }
    if !event.paths.iter().any(|path| paths.contains(path)) {
        return None;
    }
    Some(event.paths.iter().any(|path| dirs.contains(path)))
}

fn start(
    plan: &Plan,
    changed: impl Fn() + Send + Sync + 'static,
    stale: Arc<AtomicBool>,
) -> (Option<notify::RecommendedWatcher>, bool) {
    let (paths, dirs) = (plan.paths.clone(), plan.dirs.clone());
    let handler = move |event: notify::Result<notify::Event>| {
        if let Err(e) = &event {
            log::debug!("dns: watching the system files: {e}");
        }
        if let Some(set_again) = reaction(&event, &paths, &dirs) {
            if set_again {
                stale.store(true, Ordering::Release);
            }
            changed();
        }
    };
    let config = notify::Config::default().with_event_kinds(EventKindMask::CORE);
    let mut watcher = match notify::RecommendedWatcher::new(handler, config) {
        Ok(watcher) => watcher,
        Err(e) => {
            log::warn!("dns: cannot watch the system files, trying again later: {e}");
            return (None, true);
        }
    };
    // One that is not there now is watched through an ancestor, which says when it comes.
    let mut failed = false;
    for dir in &plan.present {
        if let Err(e) = watcher.watch(Path::new(dir), RecursiveMode::NonRecursive) {
            log::warn!("dns: cannot watch {}, trying again later: {e}", dir.display());
            failed = true;
        }
    }
    (Some(watcher), failed)
}

#[cfg(test)]
mod tests {
    use super::DnsWatch;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A directory of the test's own, removed with the first.
    fn dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::Builder::new().prefix("gosub-dns-watch-").tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        (tmp, dir)
    }

    fn watch(files: &[PathBuf]) -> (DnsWatch, mpsc::Receiver<()>) {
        let mut watch = DnsWatch::default();
        let (_, rx) = rewatch(&mut watch, files);
        (watch, rx)
    }

    /// Sets the watch on `files` again, telling a new channel: whether it changed, and that
    /// channel. Only changes made after this returns count, on the channel and for the next
    /// update.
    fn rewatch(watch: &mut DnsWatch, files: &[PathBuf]) -> (bool, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let tx = parking_lot::Mutex::new(tx);
        let changed = watch.update(files, move || {
            let _ = tx.lock().send(());
        });
        settle(watch, &rx);
        (changed, rx)
    }

    fn heard(rx: &mpsc::Receiver<()>, within: Duration) -> bool {
        rx.recv_timeout(within).is_ok()
    }

    /// Lets the changes made before the watch was set go by: FSEvents reports the writes of
    /// the last moment too, inotify only what comes after. Windows is not known to report them,
    /// but waits as well.
    fn settle(watch: &DnsWatch, rx: &mpsc::Receiver<()>) {
        if cfg!(target_os = "linux") {
            return;
        }
        while heard(rx, Duration::from_millis(500)) {}
        // A directory made before the watch marks it stale as one made again does.
        watch.stale.store(false, Ordering::Release);
    }

    /// Lets the rest of the events of one change go by.
    fn drain(rx: &mpsc::Receiver<()>) {
        while heard(rx, Duration::from_millis(200)) {}
    }

    /// A file replaced by a rename, as systemd-resolved and NetworkManager write resolv.conf,
    /// is seen, and so is one written in place.
    #[test]
    fn a_replaced_or_written_file_is_seen() {
        let (_tmp, dir) = dir();
        let file = dir.join("resolv.conf");
        std::fs::write(&file, "nameserver 192.0.2.1\n").unwrap();
        let (_watch, rx) = watch(std::slice::from_ref(&file));

        std::fs::write(dir.join("resolv.conf.new"), "nameserver 192.0.2.2\n").unwrap();
        std::fs::rename(dir.join("resolv.conf.new"), &file).unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the rename was not seen");
        drain(&rx);

        std::fs::write(&file, "nameserver 192.0.2.3\n").unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the write was not seen");
    }

    /// Reading a file is not a change: reading the configuration again would be the next one.
    #[test]
    fn a_file_that_is_only_read_is_not_seen() {
        let (_tmp, dir) = dir();
        let file = dir.join("hosts");
        std::fs::write(&file, "127.0.0.1 a.test\n").unwrap();
        let (_watch, rx) = watch(std::slice::from_ref(&file));

        std::fs::read(&file).unwrap();
        assert!(!heard(&rx, Duration::from_millis(500)), "a read was taken for a change");
    }

    /// Another file in the same directory is not a change.
    #[test]
    fn another_file_in_the_directory_is_not_seen() {
        let (_tmp, dir) = dir();
        let file = dir.join("hosts");
        std::fs::write(&file, "127.0.0.1 a.test\n").unwrap();
        let (_watch, rx) = watch(std::slice::from_ref(&file));

        std::fs::write(dir.join("hosts.allow"), "ALL: LOCAL\n").unwrap();
        assert!(
            !heard(&rx, Duration::from_millis(500)),
            "a file next to it was taken for it"
        );
    }

    /// A file that is a symlink is watched where it points too: the target changes, the
    /// link does not.
    #[cfg(unix)]
    #[test]
    fn the_target_of_a_symlink_is_watched() {
        let (_tmp, dir) = dir();
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let target = dir.join("run").join("resolv.conf");
        std::fs::write(&target, "nameserver 192.0.2.1\n").unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (_watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::write(&target, "nameserver 192.0.2.2\n").unwrap();
        assert!(
            heard(&rx, Duration::from_secs(5)),
            "a change to the target was not seen"
        );
    }

    /// A symlink to a file that is not there yet, as `/etc/resolv.conf` before
    /// systemd-resolved writes its stub: the target is seen when it comes.
    #[cfg(unix)]
    #[test]
    fn the_missing_target_of_a_symlink_is_seen_when_it_comes() {
        let (_tmp, dir) = dir();
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/stub-resolv.conf", &link).unwrap();
        let (_watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::write(dir.join("run").join("stub-resolv.conf"), "nameserver 192.0.2.1\n").unwrap();
        assert!(
            heard(&rx, Duration::from_secs(5)),
            "the target was not seen when it came"
        );
    }

    /// A symlink's target directory removed and made again, as a resolver service may do when
    /// it restarts: the file in the new directory is seen, once the watch is set again as the
    /// I/O thread does after each change.
    #[cfg(unix)]
    #[test]
    fn a_target_directory_made_again_is_watched_again() {
        let (_tmp, dir) = dir();
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.1\n").unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/stub-resolv.conf", &link).unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::remove_dir_all(&run).unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the removal was not seen");
        drain(&rx);
        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "a removed directory did not set the watch again");
        std::fs::create_dir_all(&run).unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "the directory coming back was not seen"
        );
        drain(&again);
        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "a directory made again did not set the watch again");
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.2\n").unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "the file in the new directory was not seen"
        );
    }

    /// A target directory removed and made again before the watch is set again, as within
    /// the I/O thread's wait after a change: the next update still sets it again, and a change
    /// in the new directory is seen.
    #[cfg(unix)]
    #[test]
    fn a_directory_remade_before_the_next_update_is_watched_again() {
        let (_tmp, dir) = dir();
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.1\n").unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/stub-resolv.conf", &link).unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::remove_dir_all(&run).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.2\n").unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the removal was not seen");
        drain(&rx);

        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "a directory made again kept its dead watch");
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.3\n").unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "a change in the new directory was not seen"
        );
    }

    /// A directory on the way to the file that is a symlink, pointed at another directory: the
    /// file there is the one read now, and a change to it is seen.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_pointed_elsewhere_is_seen() {
        let (_tmp, dir) = dir();
        let run = dir.join("run");
        for (name, server) in [("a", "192.0.2.1"), ("b", "192.0.2.2")] {
            std::fs::create_dir_all(run.join(name)).unwrap();
            std::fs::write(run.join(name).join("resolv.conf"), format!("nameserver {server}\n")).unwrap();
        }
        std::os::unix::fs::symlink("a", run.join("current")).unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/current/resolv.conf", &link).unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&link));

        // Pointed elsewhere in one step, as a service switching configurations does.
        std::os::unix::fs::symlink("b", run.join("current.new")).unwrap();
        std::fs::rename(run.join("current.new"), run.join("current")).unwrap();
        assert!(
            heard(&rx, Duration::from_secs(5)),
            "the directory pointed elsewhere was not seen"
        );

        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "the watch stayed on the old directory");
        std::fs::write(run.join("b").join("resolv.conf"), "nameserver 192.0.2.3\n").unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "a change in the new directory was not seen"
        );
    }

    /// The same with the file right in the directory and nothing watched above it: the
    /// directory's own removal says its watch is gone, or on Windows the error reading it.
    #[test]
    fn a_directory_remade_under_an_unwatched_parent_is_watched_again() {
        let (_tmp, dir) = dir();
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let hosts = run.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 a.test\n").unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&hosts));

        std::fs::remove_dir_all(&run).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(&hosts, "127.0.0.1 b.test\n").unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the removal was not seen");
        drain(&rx);

        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&hosts));
        assert!(set, "a directory made again kept its dead watch");
        std::fs::write(&hosts, "127.0.0.1 c.test\n").unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "a change in the new directory was not seen"
        );
    }

    /// Once the watch is set again it stays: a removal is not taken for a change twice.
    #[cfg(unix)]
    #[test]
    fn a_removed_directory_sets_the_watch_again_once() {
        let (_tmp, dir) = dir();
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("stub-resolv.conf"), "nameserver 192.0.2.1\n").unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/stub-resolv.conf", &link).unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::remove_dir_all(&run).unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the removal was not seen");
        drain(&rx);
        assert!(watch.update(std::slice::from_ref(&link), || {}));
        assert!(
            !watch.update(std::slice::from_ref(&link), || {}),
            "the removal set the watch again twice"
        );
    }

    /// Events lost to a full queue (inotify says so in an event without paths) make the files
    /// be read again and the watch set again; a change elsewhere does nothing.
    #[test]
    fn lost_events_read_the_files_again() {
        use notify::event::{DataChange, Flag, ModifyKind};
        use notify::{Event, EventKind};
        use std::collections::BTreeSet;
        let paths = BTreeSet::from([PathBuf::from("/etc"), PathBuf::from("/etc/hosts")]);
        let dirs = BTreeSet::from([PathBuf::from("/etc")]);
        let reaction = |event: Event| super::reaction(&Ok(event), &paths, &dirs);
        let written = EventKind::Modify(ModifyKind::Data(DataChange::Any));

        assert_eq!(
            reaction(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
            Some(true)
        );
        assert_eq!(reaction(Event::new(written).add_path("/etc/hosts".into())), Some(false));
        assert_eq!(reaction(Event::new(written).add_path("/etc/passwd".into())), None);
    }

    /// An error from the watcher, as Windows gives for a watched directory removed and made
    /// again, makes the files be read again and the watch set again: the watch it was about
    /// is gone.
    #[test]
    fn an_error_from_the_watcher_sets_the_watch_again() {
        use std::collections::BTreeSet;
        let paths = BTreeSet::from([PathBuf::from("/etc"), PathBuf::from("/etc/hosts")]);
        let dirs = BTreeSet::from([PathBuf::from("/etc")]);
        let reaction = |error: notify::Error| super::reaction(&Err(error), &paths, &dirs);
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        assert_eq!(
            reaction(notify::Error::io(denied()).add_path("/etc".into())),
            Some(true)
        );
        assert_eq!(reaction(notify::Error::io(denied())), Some(true));
    }

    /// A directory that cannot be watched now (no read permission here; out of inotify
    /// watches in practice) is tried again at the next update, and watched once it can be.
    // inotify needs read permission on the directory; FSEvents does not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_watch_that_could_not_be_set_is_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = dir();
        let etc = dir.join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let hosts = etc.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 a.test\n").unwrap();
        std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&etc).is_ok() {
            // Root reads it anyway: nothing fails to watch.
            std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let (mut watch, _rx) = watch(std::slice::from_ref(&hosts));
        assert!(watch.failed(), "a directory without read permission was watched");

        std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&hosts));
        assert!(set, "the watch was not tried again");
        assert!(!watch.failed());
        std::fs::write(&hosts, "127.0.0.1 b.test\n").unwrap();
        assert!(
            heard(&again, Duration::from_secs(5)),
            "a change after the retry was not seen"
        );
    }

    /// One directory watched and another not: with no files left to watch, the watch that was
    /// set goes too.
    // inotify needs read permission on the directory; FSEvents does not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_partly_set_watch_goes_when_nothing_is_left_to_watch() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = dir();
        let (denied, open) = (dir.join("denied"), dir.join("open"));
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&denied).is_ok() {
            // Root reads it anyway: nothing fails to watch.
            return;
        }
        let files = [denied.join("hosts"), open.join("resolv.conf")];
        let (mut watch, rx) = watch(&files);
        assert!(watch.failed());

        assert!(watch.update(&[], || {}), "the partly set watch was kept");
        assert!(!watch.failed());
        std::fs::write(open.join("resolv.conf"), "nameserver 192.0.2.1\n").unwrap();
        assert!(
            !heard(&rx, Duration::from_millis(500)),
            "a file no longer watched was seen"
        );
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A symlink into directories of which two levels are not there yet: each level is seen
    /// when it comes, and so is the file, with the watch set again after each change.
    #[cfg(unix)]
    #[test]
    fn missing_directories_are_seen_level_by_level() {
        let (_tmp, dir) = dir();
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("run/systemd/resolve/stub-resolv.conf", &link).unwrap();
        let (mut watch, rx) = watch(std::slice::from_ref(&link));

        std::fs::create_dir(dir.join("run/systemd")).unwrap();
        assert!(heard(&rx, Duration::from_secs(5)), "the first level was not seen");
        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "the first level did not set the watch again");
        std::fs::create_dir(dir.join("run/systemd/resolve")).unwrap();
        assert!(heard(&again, Duration::from_secs(5)), "the second level was not seen");
        drain(&again);
        let (set, again) = rewatch(&mut watch, std::slice::from_ref(&link));
        assert!(set, "the second level did not set the watch again");
        std::fs::write(
            dir.join("run/systemd/resolve/stub-resolv.conf"),
            "nameserver 192.0.2.1\n",
        )
        .unwrap();
        assert!(heard(&again, Duration::from_secs(5)), "the file was not seen");
    }

    /// Setting the same files again keeps the watch; other files replace it.
    #[test]
    fn the_watch_changes_only_with_the_files() {
        let (_tmp, dir) = dir();
        let (hosts, resolv) = (dir.join("hosts"), dir.join("resolv.conf"));
        let mut watch = DnsWatch::default();
        assert!(watch.update(std::slice::from_ref(&hosts), || {}));
        assert!(!watch.update(std::slice::from_ref(&hosts), || {}));
        assert!(watch.update(&[hosts, resolv], || {}));
    }

    /// Nothing is watched when the configuration reads no file (the system mode).
    #[test]
    fn nothing_is_watched_without_files() {
        let (watch, _rx) = watch(&[]);
        assert!(watch.watcher.is_none());
    }
}
