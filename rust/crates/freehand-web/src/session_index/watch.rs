//! Optional local acceleration. A missing watch, directory move, lost events or a full
//! kernel queue always sends the caller back through the portable metadata scan.
use super::{stamp, Stamp};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use std::collections::{HashMap, HashSet};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) struct Watch {
    root: Stamp,
    fd: OwnedFd,
    dirs: HashMap<i32, PathBuf>,
    checked: Instant,
}

impl Watch {
    pub fn new(root: &Path) -> Option<Self> {
        Some(Self {
            root: stamp(root).ok()??,
            fd: inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?,
            dirs: HashMap::new(),
            checked: Instant::now(),
        })
    }

    pub fn add(&mut self, dir: &Path) -> Option<()> {
        // The kernel quota is shared with editors and other processes of the user.
        if self.dirs.len() >= 6144 {
            return None;
        }
        let flags = WatchFlags::ONLYDIR
            | WatchFlags::DONT_FOLLOW
            | WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVE
            | WatchFlags::MOVE_SELF
            | WatchFlags::DELETE_SELF
            | WatchFlags::ATTRIB
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::MODIFY;
        for path in [dir.to_path_buf(), dir.join("log"), dir.join(".state")] {
            let wd = match inotify::add_watch(&self.fd, &path, flags) {
                Ok(wd) => wd,
                // The parent watch will catch a subsequent mkdir.
                Err(Errno::NOENT) if path != dir => continue,
                Err(_) => return None,
            };
            if self.dirs.insert(wd, dir.to_owned()).is_some() {
                return None;
            }
        }
        Some(())
    }

    pub fn changed(&mut self, root: &Path) -> Option<HashSet<PathBuf>> {
        // Bound the lifetime of the fast path even for mutations inotify cannot see
        // (e.g. writes through an alias on another filesystem client).
        if stamp(root).ok()?? != self.root {
            return None;
        }
        let mut dirty = HashSet::new();
        if self.checked.elapsed() >= Duration::from_secs(5) {
            dirty.extend(self.dirs.values().cloned());
            self.checked = Instant::now();
        }
        let mut buf = [MaybeUninit::uninit(); 8192];
        let mut reader = inotify::Reader::new(&self.fd, &mut buf);
        for _ in 0..4096 {
            let event = match reader.next() {
                Ok(event) => event,
                Err(Errno::AGAIN) => return Some(dirty),
                Err(_) => return None,
            };
            if event.file_name().is_none() || event.events().contains(ReadFlags::ISDIR) {
                return None;
            }
            dirty.insert(self.dirs.get(&event.wd())?.clone());
        }
        None
    }
}
