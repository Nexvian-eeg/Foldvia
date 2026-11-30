//! One coalescing native-frame drainer. No WinRT Close/Recreate call is made
//! while the mailbox lock is held, including error and shutdown paths.
use super::{CaptureError, CaptureStats, Damage, NativeCapabilities};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::Instant;
use windows::{
    Graphics::{Capture::*, SizeInt32},
    core::{Error, HRESULT, Interface},
};

pub(super) struct NativeFrame {
    pub frame: Direct3D11CaptureFrame,
    state: Weak<Shared>,
}
impl Drop for NativeFrame {
    fn drop(&mut self) {
        if let Err(e) = self.frame.Close()
            && let Some(state) = self.state.upgrade()
        {
            state.fail("WGC frame Close", e.code());
        }
    }
}
pub(super) struct QueuedFrame {
    pub native: Arc<NativeFrame>,
    pub size: SizeInt32,
    pub timestamp: i64,
    pub acquired: Instant,
}
pub(super) struct State {
    pub pending: Option<QueuedFrame>,
    pub damage: Damage,
    pub failure: Option<(&'static str, HRESULT)>,
    pub closed: bool,
    pub paused: bool,
    pub stopping: bool,
    pub suspended: Option<super::CaptureSuspendReason>,
    pub adapter_change: Option<i64>,
    draining: bool,
    redrain: bool,
    pub stats: CaptureStats,
}
impl State {
    fn begin_drain(&mut self) -> bool {
        if self.paused || self.stopping || self.closed || self.failure.is_some() {
            return false;
        }
        if self.draining {
            // A callback can arrive after TryGetNextFrame returned empty but
            // before the active drainer releases its claim. Latch that work.
            self.redrain = true;
            return false;
        }
        self.redrain = false;
        self.draining = true;
        true
    }
    pub fn needs_pump(&self) -> bool {
        self.redrain && !self.draining
    }
}
pub(super) struct Shared {
    gate: Mutex<State>,
    pub changed: Condvar,
    capabilities: NativeCapabilities,
}
impl Shared {
    pub fn new(capabilities: NativeCapabilities) -> Self {
        Self {
            gate: Mutex::new(State {
                pending: None,
                damage: Damage::Full,
                failure: None,
                closed: false,
                paused: false,
                stopping: false,
                suspended: None,
                adapter_change: None,
                draining: false,
                redrain: false,
                stats: CaptureStats::default(),
            }),
            changed: Condvar::new(),
            capabilities,
        }
    }
    pub fn lock(&self) -> Result<MutexGuard<'_, State>, CaptureError> {
        self.gate.lock().map_err(|_| CaptureError::State)
    }
    pub fn fail(&self, operation: &'static str, code: HRESULT) {
        if let Ok(mut state) = self.gate.lock()
            && !state.stopping
            && state.failure.is_none()
        {
            state.failure = Some((operation, code));
        }
        self.changed.notify_all();
    }
    pub fn closed(&self) {
        if let Ok(mut state) = self.gate.lock() {
            state.closed = true;
        }
        self.changed.notify_all();
    }
    pub fn pause(&self, stopping: bool) -> Result<(), CaptureError> {
        let mut state = self.lock()?;
        state.paused = true;
        state.stopping |= stopping;
        while state.draining {
            state = self.changed.wait(state).map_err(|_| CaptureError::State)?;
        }
        let pending = state.pending.take();
        state.damage = Damage::Full;
        drop(state);
        drop(pending);
        Ok(())
    }
    pub fn resume(&self) -> Result<(), CaptureError> {
        self.lock()?.paused = false;
        self.changed.notify_all();
        Ok(())
    }
    pub fn pump(self: &Arc<Self>, pool: &Direct3D11CaptureFramePool) {
        let Ok(mut state) = self.lock() else {
            self.changed.notify_all();
            return;
        };
        if !state.begin_drain() {
            return;
        }
        drop(state);
        let result = (|| -> Result<(), Error> {
            // The pool has three buffers. Work remains bounded even if a driver
            // produces frames faster than this event handler can be scheduled.
            for _ in 0..super::BUFFER_COUNT {
                let mut raw = std::ptr::null_mut();
                unsafe {
                    (pool.vtable().TryGetNextFrame)(pool.as_raw(), &mut raw).ok()?;
                }
                if raw.is_null() {
                    break;
                }
                let native = Arc::new(NativeFrame {
                    frame: unsafe { Direct3D11CaptureFrame::from_raw(raw) },
                    state: Arc::downgrade(self),
                });
                let size = native.frame.ContentSize()?;
                let timestamp = native.frame.SystemRelativeTime()?.Duration;
                let damage = if self.capabilities.dirty_regions {
                    if native.frame.DirtyRegionMode()? != GraphicsCaptureDirtyRegionMode::ReportOnly
                    {
                        return Err(Error::from_hresult(
                            windows::Win32::Foundation::E_UNEXPECTED,
                        ));
                    }
                    let regions = native.frame.DirtyRegions()?;
                    let count = regions.Size()?;
                    if count > 4096 {
                        Damage::Full
                    } else {
                        let mut damage = Damage::Unchanged;
                        for index in 0..count {
                            damage.merge(Damage::from_native(regions.GetAt(index)?, size));
                        }
                        damage
                    }
                } else {
                    Damage::Full
                };
                let queued = QueuedFrame {
                    native,
                    size,
                    timestamp,
                    acquired: Instant::now(),
                };
                let old = {
                    let Ok(mut state) = self.lock() else {
                        break;
                    };
                    if state.stopping || state.paused {
                        drop(state);
                        drop(queued);
                        break;
                    }
                    state.stats.received += 1;
                    if state.suspended.is_some() {
                        drop(state);
                        drop(queued);
                        continue;
                    }
                    if state.pending.as_ref().is_some_and(|f| f.size != size) {
                        state.damage = Damage::Full;
                    }
                    state.damage.merge(damage);
                    if state.pending.is_some() {
                        state.stats.replaced += 1;
                    }
                    state.pending.replace(queued)
                };
                drop(old);
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.fail("WGC frame arrival", error.code());
        }
        if let Ok(mut state) = self.lock() {
            state.draining = false;
        }
        self.changed.notify_all();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arrival_during_a_drain_is_latched_before_the_consumer_waits() {
        let shared = Arc::new(Shared::new(NativeCapabilities {
            dirty_regions: false,
            cursor_control: false,
            frame_rate_control: false,
        }));
        assert!(shared.lock().unwrap().begin_drain());
        let arrival = shared.clone();
        std::thread::spawn(move || {
            assert!(!arrival.lock().unwrap().begin_drain());
        })
        .join()
        .unwrap();
        let mut state = shared.lock().unwrap();
        state.draining = false;
        assert!(
            state.needs_pump(),
            "the consumer must not sleep with an unserviced arrival"
        );
        assert!(state.begin_drain());
        state.draining = false;
        assert!(!state.needs_pump());
    }
}
