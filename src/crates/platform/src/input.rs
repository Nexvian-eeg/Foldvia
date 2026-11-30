//! One OS input coordinator per application; leases own only their own presses.
use crate::PlatformError;
#[cfg(windows)]
use foldvia_protocol::input::{Button, ScanCode};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Held {
    #[cfg(windows)]
    Key(ScanCode),
    #[cfg(windows)]
    Button(Button),
}
#[derive(Default)]
pub(crate) struct State {
    next: u64,
    pub(crate) leases: BTreeMap<u64, BTreeSet<Held>>,
    pending_release: BTreeSet<u64>,
}
#[derive(Clone, Default)]
pub struct InputService(Arc<Mutex<State>>);
pub struct InputLease {
    pub(crate) service: InputService,
    pub(crate) id: u64,
    pub(crate) revoked: AtomicBool,
}
impl InputService {
    pub fn lease(&self) -> Result<Arc<InputLease>, PlatformError> {
        let mut state = self.lock()?;
        state.retry_releases()?;
        state.next = state
            .next
            .checked_add(1)
            .ok_or_else(|| PlatformError::Native("input lease exhausted".into()))?;
        let id = state.next;
        state.leases.insert(id, BTreeSet::new());
        Ok(Arc::new(InputLease {
            service: self.clone(),
            id,
            revoked: AtomicBool::new(false),
        }))
    }
    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, State>, PlatformError> {
        self.0
            .lock()
            .map_err(|_| PlatformError::Native("OS input coordinator poisoned".into()))
    }
}
impl InputLease {
    /// Synchronous revocation is also called by the async worker's Drop. Input
    /// cannot outlive the session even if a driver stalls the GPU thread.
    pub fn revoke(&self) -> Result<(), PlatformError> {
        self.revoked.store(true, Ordering::Release);
        let mut state = self.service.lock()?;
        state.pending_release.insert(self.id);
        state.release(self.id)?;
        state.pending_release.remove(&self.id);
        state.leases.remove(&self.id);
        Ok(())
    }
    pub fn release(&self) -> Result<(), PlatformError> {
        let mut state = self.service.lock()?;
        state.release(self.id)
    }
}
impl State {
    pub(crate) fn retry_releases(&mut self) -> Result<(), PlatformError> {
        for id in self.pending_release.clone() {
            self.release(id)?;
            self.leases.remove(&id);
            self.pending_release.remove(&id);
        }
        Ok(())
    }
    fn release(&mut self, id: u64) -> Result<(), PlatformError> {
        let held = self.leases.get(&id).cloned().unwrap_or_default();
        for key in held {
            if !self
                .leases
                .iter()
                .any(|(owner, keys)| *owner != id && keys.contains(&key))
            {
                #[cfg(windows)]
                super::win32::input::release(key)?;
            }
            if let Some(keys) = self.leases.get_mut(&id) {
                keys.remove(&key);
            }
        }
        Ok(())
    }
}
impl Drop for InputLease {
    fn drop(&mut self) {
        if let Err(e) = self.revoke() {
            eprintln!("Foldvia input release failed: {e}");
        }
    }
}
