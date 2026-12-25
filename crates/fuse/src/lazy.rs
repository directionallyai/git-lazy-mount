//! A [`Projection`] that may not exist yet.
//!
//! `mount_lazy` lets the kernel mount come up *before* the clone, index build and
//! FSMonitor seeding have finished. Until [`LazyProjection::ready`] (or
//! [`LazyProjection::fail`]) is called the state is `Initializing`, and every
//! callback that needs the projection **waits** for it. That wait only ever
//! happens on a worker-pool thread (the call sites hand the `Arc<LazyProjection>`
//! into the pool closure), never on the serial fuser dispatch loop, so `FLUSH` and
//! friends stay serviceable (upstream invariant INV-D7).
//!
//! Setup must therefore not touch the mountpoint: a setup `git` command that stat'd
//! it would block on this latch while the latch waits on that command.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use glm_core::{Error, ErrorCode, Result};
use glm_worktree::{Attr, ContentHandle, DirEntry, Projection};

/// Upper bound on how long one callback waits for initialization. A stuck setup
/// (dead network) then fails the call with `EIO` instead of hanging forever.
const INIT_WAIT: Duration = Duration::from_secs(900);

/// Where initialization currently stands.
#[derive(Clone)]
pub enum InitState {
    /// Setup is running; the string names the current phase.
    Initializing(String),
    Ready,
    Failed(String),
}

enum Slot {
    Initializing(String),
    Ready(Arc<Projection>),
    Failed(String),
}

pub struct LazyProjection {
    slot: Mutex<Slot>,
    cv: Condvar,
}

impl LazyProjection {
    /// A latch in the `Initializing("starting")` state.
    pub fn new() -> Arc<LazyProjection> {
        Arc::new(LazyProjection {
            slot: Mutex::new(Slot::Initializing("starting".into())),
            cv: Condvar::new(),
        })
    }

    /// A latch that is already ready (the eager mount path).
    pub fn ready_now(proj: Arc<Projection>) -> Arc<LazyProjection> {
        Arc::new(LazyProjection {
            slot: Mutex::new(Slot::Ready(proj)),
            cv: Condvar::new(),
        })
    }

    /// Record the current setup phase (informational; shown by `status`).
    pub fn set_phase(&self, phase: &str) {
        let mut g = self.slot.lock().unwrap();
        if matches!(*g, Slot::Initializing(_)) {
            *g = Slot::Initializing(phase.to_string());
        }
    }

    /// Setup finished: release every waiting callback.
    pub fn ready(&self, proj: Arc<Projection>) {
        *self.slot.lock().unwrap() = Slot::Ready(proj);
        self.cv.notify_all();
    }

    /// Setup failed: every callback (now and later) returns `EIO` with this reason.
    pub fn fail(&self, reason: impl Into<String>) {
        *self.slot.lock().unwrap() = Slot::Failed(reason.into());
        self.cv.notify_all();
    }

    pub fn state(&self) -> InitState {
        match &*self.slot.lock().unwrap() {
            Slot::Initializing(p) => InitState::Initializing(p.clone()),
            Slot::Ready(_) => InitState::Ready,
            Slot::Failed(e) => InitState::Failed(e.clone()),
        }
    }

    /// Block until setup is done. Never call this on the fuser dispatch thread.
    pub fn wait(&self) -> Result<Arc<Projection>> {
        let mut g = self.slot.lock().unwrap();
        let deadline = std::time::Instant::now() + INIT_WAIT;
        loop {
            match &*g {
                Slot::Ready(p) => return Ok(Arc::clone(p)),
                Slot::Failed(e) => {
                    return Err(Error::new(
                        ErrorCode::Internal,
                        format!("mount setup failed: {e}"),
                    ))
                }
                Slot::Initializing(_) => {}
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::new(
                    ErrorCode::Internal,
                    "mount setup still running (timed out waiting)",
                ));
            }
            g = self.cv.wait_timeout(g, left).unwrap().0;
        }
    }

    fn try_get(&self) -> Option<Arc<Projection>> {
        match &*self.slot.lock().unwrap() {
            Slot::Ready(p) => Some(Arc::clone(p)),
            _ => None,
        }
    }

    // --- Projection surface used by the FUSE layer (each waits for setup) ---

    /// Never blocks: nothing can have been looked up before setup finished.
    pub fn forget(&self, ino: u64, n: u64) {
        if let Some(p) = self.try_get() {
            p.forget(ino, n);
        }
    }
    pub fn lookup(&self, parent: u64, name: &[u8]) -> Result<Option<Attr>> {
        self.wait()?.lookup(parent, name)
    }
    pub fn getattr(&self, ino: u64) -> Result<Attr> {
        self.wait()?.getattr(ino)
    }
    pub fn truncate(&self, ino: u64, size: u64) -> Result<()> {
        self.wait()?.truncate(ino, size)
    }
    pub fn set_executable(&self, ino: u64, exec: bool) -> Result<()> {
        self.wait()?.set_executable(ino, exec)
    }
    pub fn readlink(&self, ino: u64) -> Result<Vec<u8>> {
        self.wait()?.readlink(ino)
    }
    pub fn open_write(&self, ino: u64, truncate: bool) -> Result<std::fs::File> {
        self.wait()?.open_write(ino, truncate)
    }
    pub fn open_content(&self, ino: u64) -> Result<ContentHandle> {
        self.wait()?.open_content(ino)
    }
    pub fn create(
        &self,
        parent: u64,
        name: &[u8],
        executable: bool,
    ) -> Result<(Attr, std::fs::File)> {
        self.wait()?.create(parent, name, executable)
    }
    pub fn mkdir(&self, parent: u64, name: &[u8]) -> Result<Attr> {
        self.wait()?.mkdir(parent, name)
    }
    pub fn unlink(&self, parent: u64, name: &[u8]) -> Result<()> {
        self.wait()?.unlink(parent, name)
    }
    pub fn rmdir(&self, parent: u64, name: &[u8]) -> Result<()> {
        self.wait()?.rmdir(parent, name)
    }
    pub fn rename(
        &self,
        parent: u64,
        name: &[u8],
        newparent: u64,
        newname: &[u8],
        flags: u32,
    ) -> Result<()> {
        self.wait()?.rename(parent, name, newparent, newname, flags)
    }
    pub fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Result<Attr> {
        self.wait()?.symlink(parent, name, target)
    }
    pub fn readdir(&self, ino: u64) -> Result<Vec<DirEntry>> {
        self.wait()?.readdir(ino)
    }
    pub fn readahead_on_open(&self, ino: u64) {
        if let Some(p) = self.try_get() {
            p.readahead_on_open(ino);
        }
    }
    pub fn prefetch_siblings(&self, ino: u64) {
        if let Some(p) = self.try_get() {
            p.prefetch_siblings(ino);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callbacks_wait_until_failed_then_error_and_stay_failed() {
        let lazy = LazyProjection::new();
        assert!(matches!(lazy.state(), InitState::Initializing(_)));
        lazy.set_phase("cloning");
        match lazy.state() {
            InitState::Initializing(p) => assert_eq!(p, "cloning"),
            _ => panic!("expected initializing"),
        }
        // A waiter blocks until `fail` is called, then gets the reason.
        let l2 = lazy.clone();
        let waiter = std::thread::spawn(move || l2.getattr(1).err().map(|e| e.to_string()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !waiter.is_finished(),
            "getattr must block while initializing"
        );
        lazy.fail("boom");
        let msg = waiter.join().unwrap().expect("must be an error");
        assert!(msg.contains("boom"), "{msg}");
        // Later calls fail immediately; forget never blocks or panics.
        assert!(lazy.readdir(1).is_err());
        lazy.forget(5, 1);
        assert!(matches!(lazy.state(), InitState::Failed(_)));
    }
}
