//! One application budget shared by file and clipboard channels of a session.
use foldvia_media::flow::Pacer;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkRate {
    QuicOnly,
    Limited(u64),
    Paused,
}
struct State {
    rate: BulkRate,
    pacer: Option<Pacer>,
}
pub struct BulkGate {
    packet_carrier: bool,
    shared: Option<(std::sync::Arc<foldvia_media::qos::Qos>, u64)>,
    state: Mutex<State>,
    acquiring: tokio::sync::Mutex<()>,
    changed: Notify,
}
impl BulkGate {
    /// With no active media, Quinn alone determines reliable throughput.
    pub fn quic_only() -> Self {
        Self {
            packet_carrier: false,
            shared: None,
            acquiring: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                rate: BulkRate::QuicOnly,
                pacer: None,
            }),
            changed: Notify::new(),
        }
    }
    pub fn with_packet_carrier(mut self, enabled: bool) -> Self {
        self.packet_carrier = enabled;
        self
    }
    pub fn shared(qos: std::sync::Arc<foldvia_media::qos::Qos>) -> Result<Self, crate::CoreError> {
        let id = qos.register()?;
        let mut gate = Self::quic_only();
        gate.shared = Some((qos, id));
        Ok(gate)
    }
    pub fn media_limit(&self, demand: u64) -> Result<Option<u64>, crate::CoreError> {
        Ok(match &self.shared {
            Some((qos, id)) => qos.media_demand(*id, demand)?,
            None => None,
        })
    }
    pub fn media_ready(
        &self,
        bytes: usize,
        now: Instant,
        deadline: Instant,
    ) -> Result<foldvia_media::qos::Admission, crate::CoreError> {
        Ok(match &self.shared {
            Some((qos, _)) => qos.media_ready(bytes, now, deadline)?,
            None => foldvia_media::qos::Admission::Ready,
        })
    }
    pub fn update(&self, rate: BulkRate) -> Result<(), crate::CoreError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::CoreError::Transition)?;
        let rate = if rate == BulkRate::Limited(0) {
            BulkRate::Paused
        } else {
            rate
        };
        if state.rate == rate {
            return Ok(());
        }
        state.rate = rate;
        if let BulkRate::Limited(bytes) = rate {
            if let Some(pacer) = &mut state.pacer {
                pacer.set_rate(bytes);
            } else {
                state.pacer = Pacer::new(bytes, Instant::now());
            }
        } else if rate == BulkRate::QuicOnly {
            state.pacer = None;
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }
    pub async fn acquire(&self, bytes: usize) -> Result<(), crate::CoreError> {
        let bytes = if self.packet_carrier {
            foldvia_transport::paths::bulk_admission_bytes(bytes)
                .ok_or(crate::CoreError::Transition)?
        } else {
            bytes
        };
        let _serial = self.acquiring.lock().await;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (ready, previous) = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| crate::CoreError::Transition)?;
                match state.rate {
                    BulkRate::QuicOnly => (Some(Instant::now()), None),
                    BulkRate::Paused => (None, None),
                    BulkRate::Limited(_) => {
                        let now = Instant::now();
                        let previous = state.pacer.clone();
                        let ready = state
                            .pacer
                            .as_mut()
                            .ok_or(crate::CoreError::Transition)?
                            .reserve(bytes, now, now + Duration::from_secs(30));
                        (ready, previous)
                    }
                }
            };
            let mut reservation = Reservation {
                gate: self,
                previous,
                committed: false,
            };
            match ready {
                Some(at) => {
                    if at > Instant::now() {
                        tokio::select! {_=tokio::time::sleep_until(at.into())=>{},_=&mut changed=>continue}
                    }
                    if let Some((qos, _)) = &self.shared {
                        // The local reservation is already ready. A later local
                        // estimate applies to the next bounded record; restarting
                        // partial global admission here would charge it twice.
                        qos.bulk(bytes).await?;
                    }
                    reservation.committed = true;
                    return Ok(());
                }
                None => {
                    tokio::select! {_=&mut changed=>{},_=tokio::time::sleep(Duration::from_millis(100))=>{}}
                }
            }
        }
    }
}
impl Drop for BulkGate {
    fn drop(&mut self) {
        if let Some((qos, id)) = &self.shared {
            qos.unregister(*id);
        }
    }
}
/// The async serial guard stays alive until this transaction is dropped. Rate
/// changes and cancellation refund an unsent reservation without losing the
/// newly selected rate or charging the same bytes repeatedly.
struct Reservation<'a> {
    gate: &'a BulkGate,
    previous: Option<Pacer>,
    committed: bool,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(mut previous) = self.previous.take()
            && let Ok(mut state) = self.gate.state.lock()
            && state.rate != BulkRate::QuicOnly
        {
            if let BulkRate::Limited(rate) = state.rate {
                previous.set_rate(rate);
            }
            state.pacer = Some(previous);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn frequent_budget_updates_and_cancellation_do_not_starve_bulk() {
        let gate = std::sync::Arc::new(BulkGate::quic_only());
        gate.update(BulkRate::Limited(10_000)).unwrap();
        gate.acquire(1000).await.unwrap();
        let updates = gate.clone();
        let updating = tokio::spawn(async move {
            for n in 0..40 {
                updates
                    .update(BulkRate::Limited(if n % 2 == 0 { 10_000 } else { 11_000 }))
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        tokio::time::timeout(Duration::from_millis(300), gate.acquire(1000))
            .await
            .unwrap()
            .unwrap();
        updating.await.unwrap();
        gate.update(BulkRate::Limited(1000)).unwrap();
        gate.acquire(1000).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), gate.acquire(1000))
                .await
                .is_err()
        );
        gate.update(BulkRate::Limited(100_000)).unwrap();
        tokio::time::timeout(Duration::from_millis(1100), gate.acquire(1000))
            .await
            .unwrap()
            .unwrap();
    }
}
