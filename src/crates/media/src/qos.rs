//! Application egress admission. Path congestion control remains with each
//! authenticated transport; no unrelated path estimates are added as capacity.
use crate::flow::Pacer;
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("shared egress scheduler state is unavailable")]
pub struct QosError;
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub sessions: usize,
    pub media_sessions: usize,
    pub limit_bytes_per_second: Option<u64>,
    pub media_bytes_per_second: u64,
    pub bulk_bytes_per_second: Option<u64>,
}
/// Waiting does not reserve future global credit. Real-time packets can compete
/// again at the wake-up time instead of queuing behind prepaid file records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Ready,
    Wait(Instant),
    Expired,
}
#[derive(Default)]
struct Member {
    demand: u64,
    allocation: u64,
}
struct State {
    next: u64,
    limit: Option<u64>,
    members: BTreeMap<u64, Member>,
    bulk_rate: Option<u64>,
    bulk: Option<Pacer>,
    total: Option<Pacer>,
}
pub struct Qos {
    state: Mutex<State>,
    bulk_serial: tokio::sync::Mutex<()>,
    changed: Notify,
}
impl Qos {
    pub fn new(limit_mbps: u32) -> Self {
        let mut state = State {
            next: 0,
            limit: rate(limit_mbps),
            members: BTreeMap::new(),
            bulk_rate: None,
            bulk: None,
            total: None,
        };
        state.recompute(Instant::now());
        Self {
            state: Mutex::new(state),
            bulk_serial: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
        }
    }
    pub fn set_limit(&self, limit_mbps: u32) -> Result<(), QosError> {
        let mut state = self.state.lock().map_err(|_| QosError)?;
        let limit = rate(limit_mbps);
        if state.limit == limit {
            return Ok(());
        }
        state.limit = limit;
        state.recompute(Instant::now());
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }
    pub fn snapshot(&self) -> Result<Snapshot, QosError> {
        let s = self.state.lock().map_err(|_| QosError)?;
        Ok(Snapshot {
            sessions: s.members.len(),
            media_sessions: s.members.values().filter(|m| m.demand > 0).count(),
            limit_bytes_per_second: s.limit,
            media_bytes_per_second: s
                .members
                .values()
                .fold(0u64, |sum, m| sum.saturating_add(m.allocation)),
            bulk_bytes_per_second: s.bulk_rate,
        })
    }
    pub fn register(&self) -> Result<u64, QosError> {
        let mut state = self.state.lock().map_err(|_| QosError)?;
        state.next = state.next.checked_add(1).ok_or(QosError)?;
        let id = state.next;
        state.members.insert(id, Member::default());
        Ok(id)
    }
    pub fn unregister(&self, id: u64) {
        if let Ok(mut s) = self.state.lock() {
            s.members.remove(&id);
            s.recompute(Instant::now());
        }
        self.changed.notify_waiters();
    }
    pub fn media_demand(&self, id: u64, demand: u64) -> Result<Option<u64>, QosError> {
        let mut s = self.state.lock().map_err(|_| QosError)?;
        let m = s.members.get_mut(&id).ok_or(QosError)?;
        let changed = m.demand != demand;
        m.demand = demand;
        if changed {
            s.recompute(Instant::now());
        }
        let allocation = s.limit.map(|_| s.members[&id].allocation);
        drop(s);
        if changed {
            self.changed.notify_waiters();
        }
        Ok(allocation)
    }
    pub fn media_ready(
        &self,
        bytes: usize,
        now: Instant,
        deadline: Instant,
    ) -> Result<Admission, QosError> {
        let mut s = self.state.lock().map_err(|_| QosError)?;
        Ok(s.admit(bytes, now, deadline))
    }
    pub async fn bulk(&self, bytes: usize) -> Result<(), QosError> {
        // Tokio's FIFO mutex gives competing file/text writers one chunk each;
        // a slow path waits at its local gate before joining this shared queue.
        let _serial = self.bulk_serial.lock().await;
        let mut remaining = bytes;
        'chunk: while remaining > 0 {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // A quantum bounds interference with real-time packets even when
            // this call admits a whole reliable encrypted record.
            let quantum = remaining.min(1200);
            let (ready, previous) = {
                let mut s = self.state.lock().map_err(|_| QosError)?;
                match s.bulk_rate {
                    None => return Ok(()),
                    Some(0) => (None, None),
                    Some(_) => {
                        let now = Instant::now();
                        let previous = s.bulk.clone();
                        let ready = s.bulk.as_mut().ok_or(QosError)?.reserve(
                            quantum,
                            now,
                            now + Duration::from_secs(30),
                        );
                        (ready, previous)
                    }
                }
            };
            let mut reservation = Refund {
                owner: self,
                previous,
                committed: false,
            };
            match ready {
                Some(at) => {
                    if at > Instant::now() {
                        tokio::select! { _=tokio::time::sleep_until(at.into())=>{},_=&mut changed=>continue 'chunk }
                    }
                    loop {
                        let now = Instant::now();
                        let admission = self.state.lock().map_err(|_| QosError)?.admit(
                            quantum,
                            now,
                            now + Duration::from_secs(30),
                        );
                        match admission {
                            Admission::Ready => {
                                reservation.committed = true;
                                remaining -= quantum;
                                break;
                            }
                            Admission::Wait(at) => {
                                tokio::select! {_=tokio::time::sleep_until(at.into())=>{},_=&mut changed=>continue 'chunk}
                            }
                            Admission::Expired => return Err(QosError),
                        }
                    }
                }
                None => {
                    tokio::select! {_=&mut changed=>{},_=tokio::time::sleep(Duration::from_millis(100))=>{}}
                }
            }
        }
        Ok(())
    }
}
fn rate(mbps: u32) -> Option<u64> {
    (mbps > 0).then_some(mbps as u64 * 125_000)
}
fn set_pacer(p: &mut Option<Pacer>, rate: Option<u64>, now: Instant) {
    match rate {
        Some(r) if r > 0 => {
            if let Some(p) = p {
                p.set_rate(r);
            } else {
                *p = Pacer::new(r, now);
            }
        }
        // Pausing a class must preserve its debt. Only disabling the explicit
        // limit clears pacing state.
        Some(0) => {}
        None => *p = None,
        Some(_) => unreachable!(),
    }
}
impl State {
    fn admit(&mut self, bytes: usize, now: Instant, deadline: Instant) -> Admission {
        if now >= deadline {
            return Admission::Expired;
        }
        let Some(pacer) = &self.total else {
            return Admission::Ready;
        };
        let mut candidate = pacer.clone();
        match candidate.reserve(bytes, now, deadline) {
            Some(at) if at <= now => {
                self.total = Some(candidate);
                Admission::Ready
            }
            Some(at) => Admission::Wait(at),
            None => Admission::Expired,
        }
    }
    fn recompute(&mut self, now: Instant) {
        let available = self.limit.map(|r| r * 9 / 10); // reliable control and wire overhead reserve
        let mut demands: Vec<_> = self.members.iter().map(|(&id, m)| (id, m.demand)).collect();
        demands.sort_by_key(|&(id, demand)| (demand, id));
        let mut remaining = available.unwrap_or(u64::MAX);
        let mut count = demands.iter().filter(|(_, d)| *d > 0).count() as u64;
        for (id, demand) in demands {
            let allocated = if demand == 0 {
                0
            } else if available.is_none() {
                demand
            } else {
                demand.min(remaining / count)
            };
            self.members.get_mut(&id).unwrap().allocation = allocated;
            if demand > 0 {
                remaining = remaining.saturating_sub(allocated);
                count -= 1;
            }
        }
        self.bulk_rate = available.map(|_| remaining);
        set_pacer(&mut self.bulk, self.bulk_rate, now);
        set_pacer(&mut self.total, available, now);
    }
}
struct Refund<'a> {
    owner: &'a Qos,
    previous: Option<Pacer>,
    committed: bool,
}
impl Drop for Refund<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(mut p) = self.previous.take()
            && let Ok(mut s) = self.owner.state.lock()
            && let Some(rate) = s.bulk_rate
        {
            if rate > 0 {
                p.set_rate(rate);
            }
            s.bulk = Some(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_is_max_min_fair_and_bulk_is_one_remaining_budget() {
        let q = Qos::new(40);
        let a = q.register().unwrap();
        let b = q.register().unwrap();
        let c = q.register().unwrap();
        q.media_demand(a, 1_000_000).unwrap();
        q.media_demand(b, 10_000_000).unwrap();
        q.media_demand(c, 10_000_000).unwrap();
        assert_eq!(q.media_demand(a, 1_000_000).unwrap(), Some(1_000_000));
        assert_eq!(q.media_demand(b, 10_000_000).unwrap(), Some(1_750_000));
        assert_eq!(q.media_demand(c, 10_000_000).unwrap(), Some(1_750_000));
        assert_eq!(q.snapshot().unwrap().bulk_bytes_per_second, Some(0));
        q.unregister(c);
        q.media_demand(b, 1_000_000).unwrap();
        assert_eq!(q.snapshot().unwrap().bulk_bytes_per_second, Some(2_500_000));
        q.set_limit(0).unwrap();
        assert_eq!(q.media_demand(b, 20_000_000).unwrap(), None);
        assert_eq!(q.snapshot().unwrap().bulk_bytes_per_second, None);
    }
    #[tokio::test]
    async fn media_churn_cannot_reset_bulk_credit() {
        let q = Qos::new(1);
        let id = q.register().unwrap();
        let start = Instant::now();
        let mut bytes = 0;
        for _ in 0..4 {
            q.media_demand(id, 1_000_000).unwrap();
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match q.media_ready(1000, Instant::now(), deadline).unwrap() {
                    Admission::Ready => break,
                    Admission::Wait(at) => tokio::time::sleep_until(at.into()).await,
                    Admission::Expired => panic!("unexpected expiry"),
                }
            }
            q.media_demand(id, 0).unwrap();
            q.bulk(16_000).await.unwrap();
            bytes += 17_000;
        }
        assert!(
            bytes as f64 <= 112_500.0 * start.elapsed().as_secs_f64() + 18_000.0,
            "media churn minted admission credit: {bytes} bytes in {:?}",
            start.elapsed()
        );
    }
    #[test]
    fn waiting_and_expired_packets_do_not_spend_global_credit() {
        let q = Qos::new(1);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        assert_eq!(
            q.media_ready(1200, now, deadline).unwrap(),
            Admission::Ready
        );
        let wait = q.media_ready(1200, now, deadline).unwrap();
        assert!(matches!(wait, Admission::Wait(_)));
        assert_eq!(q.media_ready(1200, now, deadline).unwrap(), wait);
        assert_eq!(q.media_ready(1200, now, now).unwrap(), Admission::Expired);
        let Admission::Wait(at) = wait else {
            unreachable!()
        };
        assert_eq!(q.media_ready(1200, at, deadline).unwrap(), Admission::Ready);
    }
    #[tokio::test]
    async fn cancelled_wait_and_media_departure_release_bulk() {
        let q = std::sync::Arc::new(Qos::new(1));
        let id = q.register().unwrap();
        q.media_demand(id, 1_000_000).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), q.bulk(16_384))
                .await
                .is_err()
        );
        q.unregister(id);
        tokio::time::timeout(Duration::from_millis(200), q.bulk(16_384))
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), q.bulk(16_384))
                .await
                .is_err()
        );
        q.set_limit(40).unwrap();
        tokio::time::timeout(Duration::from_millis(200), q.bulk(16_384))
            .await
            .unwrap()
            .unwrap();
    }
}
