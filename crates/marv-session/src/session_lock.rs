//! marv-rs only: one Marv at a time in a saved conversation.
//!
//! Two Marvs that resumed the same one (`marv -c` in two terminals) each saved the whole file as they had it, so the
//! last to save won and the other's turns were gone. The Marv a conversation is open in holds a lock on
//! `<session>.lock`, beside its file (the file itself is replaced by every save, so it can't be what's locked). The
//! kernel lets go of it when the process ends, however it ends: a crash never leaves a conversation locked, and a
//! reused pid can't look like its holder. Another session of the same process (an SDK host, `marv serve`, which has a
//! check of its own) isn't kept out.
//!
//! Best effort: where the file system has no locks, or the lock can't be made, nothing is refused.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// How long a resume waits for a lock that looks held.
pub(crate) const GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// The lock of the conversation a session is in. Dropped, it's let go.
#[derive(Debug, Default)]
pub(crate) struct SessionLock {
    held: Option<(PathBuf, File)>,
}

/// The lock file of a session file (`SessionStore::file`).
pub(crate) fn lock_file(session: &Path) -> PathBuf {
    session.with_extension("lock")
}

/// The conversation is open in another Marv.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OpenElsewhere {
    pub pid: Option<u32>,
}

impl OpenElsewhere {
    pub(crate) fn message(&self) -> String {
        let pid = self.pid.map(|p| format!(" (process {p})")).unwrap_or_default();
        format!("it's open in another Marv{pid}. Close it there first, or type /fork there and continue the copy here")
    }
}

impl SessionLock {
    /// Holds `session`'s lock instead of the one held so far. On an error the one held so far is kept.
    pub(crate) fn hold(&mut self, session: &Path) -> Result<(), OpenElsewhere> {
        let path = lock_file(session);
        if self.held.as_ref().is_some_and(|(held, _)| *held == path) {
            return Ok(());
        }
        // Nothing saved yet: nothing another Marv could open (and no folder is made for it).
        if !session.is_file() {
            self.held = None;
            return Ok(());
        }
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&path);
        let Ok(mut file) = opened else {
            self.held = None;
            return Ok(());
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0).and_then(|()| file.write_all(std::process::id().to_string().as_bytes()));
                self.held = Some((path, file));
                Ok(())
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut text = String::new();
                let _ = file.rewind().and_then(|()| file.read_to_string(&mut text));
                let pid = text.trim().parse().ok();
                if pid == Some(std::process::id()) {
                    self.held = None;
                    return Ok(());
                }
                Err(OpenElsewhere { pid })
            }
            Err(std::fs::TryLockError::Error(_)) => {
                self.held = None;
                Ok(())
            }
        }
    }

    pub(crate) fn release(&mut self) {
        self.held = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_open_elsewhere_is_refused_until_it_is_let_go() {
        let dir = std::env::temp_dir().join(format!("marv-session-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.json"), dir.join("b.json"));
        let mut mine = SessionLock::default();
        assert_eq!(mine.hold(&a), Ok(()), "not saved yet");
        assert!(!lock_file(&a).exists());
        std::fs::write(&a, "{}").unwrap();
        std::fs::write(&b, "{}").unwrap();
        mine.hold(&b).unwrap();
        // Another process's: its own handle, its own pid in the file.
        let mut theirs = File::create(lock_file(&a)).unwrap();
        theirs.write_all(b"1").unwrap();
        theirs.lock().unwrap();
        assert_eq!(mine.hold(&a), Err(OpenElsewhere { pid: Some(1) }));
        assert_eq!(mine.held.as_ref().unwrap().0, lock_file(&b), "the one it has stays");
        drop(theirs);
        // Another test starting a process can hold a copy of it for a moment.
        let started = std::time::Instant::now();
        while mine.hold(&a).is_err() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "never let go");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read_to_string(lock_file(&a)).unwrap(), std::process::id().to_string());
        // Another session of this process isn't kept out.
        assert_eq!(SessionLock::default().hold(&a), Ok(()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
