//! Audio codec/endpoint lifecycle owned by the desktop session. Route selection,
//! congestion and recovery stay with its parent; this module never reconnects.
use super::{VideoError, runtime::MediaDelivery};
use crate::{
    audio::{AudioHub, Captured, Playback, Subscription},
    bulk::BulkGate,
};
use bytes::Bytes;
use foldvia_media::{
    audio::{MAX_OPUS, Packet},
    qos::Admission,
};
use foldvia_protocol::video::{VideoControl, VideoFeedback};
use foldvia_transport::{hub::MediaLink, udp::Purpose};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

enum Phase {
    Idle,
    Negotiating(Instant),
    Opening(Instant),
    Active,
    Failed,
}
struct Pending {
    bytes: Bytes,
    sequence: u64,
    ready: Instant,
    deadline: Instant,
}
pub(super) enum Event {
    Captured(Result<Captured, String>),
    Output(Option<Result<(), String>>),
    Send,
}
pub(super) struct Audio {
    enabled: bool,
    host: bool,
    muted: bool,
    /// Viewer-side: an AudioRequest is in flight; only this state may accept an
    /// in-session AudioGrant. Never inferred from settings.
    request_pending: bool,
    hub: AudioHub,
    generation: u32,
    phase: Phase,
    source: Option<Subscription>,
    output: Option<Playback>,
    outbound: Option<Pending>,
    delivery: MediaDelivery,
    last_sent: Option<Instant>,
    received: u64,
    reported: u64,
    report_at: Instant,
    error: Option<String>,
}
impl Audio {
    pub fn new(hub: AudioHub, enabled: bool, host: bool) -> Self {
        Self {
            enabled,
            host,
            muted: false,
            request_pending: false,
            hub,
            generation: 0,
            phase: Phase::Idle,
            source: None,
            output: None,
            outbound: None,
            delivery: MediaDelivery::new(0),
            last_sent: None,
            received: 0,
            reported: 0,
            report_at: Instant::now(),
            error: None,
        }
    }
    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Active)
    }
    pub fn generation(&self) -> u32 {
        self.generation
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    /// Viewer asks the host for system audio. A duplicate request is a no-op.
    pub fn request(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if self.host || self.enabled {
            return Ok(());
        }
        if self.request_pending {
            return Ok(());
        }
        self.request_pending = true;
        Self::send(control, VideoControl::AudioRequest)
    }
    /// Host authorizes a viewer request for this session only.
    pub fn authorize(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if !self.host {
            return Err("只有受控端可以授权声音。".into());
        }
        if !self.enabled {
            self.enabled = true;
            // The explicit grant must reach the viewer before AudioStart so the
            // viewer's own permission state is updated by its core, not by data.
            Self::send(control, VideoControl::AudioGrant)?;
        }
        self.start(control)
    }
    /// Host refuses a viewer request without changing the global setting.
    pub fn deny(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if !self.host {
            return Err("只有受控端可以拒绝声音请求。".into());
        }
        Self::send(control, VideoControl::AudioDenied)
    }
    /// Host withdraws audio from this session; a new request needs consent again.
    pub fn revoke(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if !self.host {
            return Err("只有受控端可以撤销声音授权。".into());
        }
        self.stop(control)?;
        self.enabled = false;
        Ok(())
    }
    pub fn set_muted(&mut self, muted: bool) {
        if !self.host {
            self.muted = muted;
        }
    }
    pub fn status(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        Some(match self.phase {
            Phase::Active => "系统声音已启用".into(),
            Phase::Failed => format!(
                "声音不可用：{}；可重试声音",
                self.error.as_deref().unwrap_or("设备已停止")
            ),
            Phase::Idle if self.generation > 0 => "系统声音已暂停".into(),
            _ => "系统声音连接中".into(),
        })
    }
    pub fn wire_rate(&self, overhead: usize) -> u64 {
        if self.host && matches!(self.phase, Phase::Active | Phase::Negotiating(_)) {
            (MAX_OPUS + 12 + overhead) as u64 * 50
        } else {
            0
        }
    }
    fn send(control: &mpsc::Sender<VideoControl>, message: VideoControl) -> Result<(), VideoError> {
        control
            .try_send(message)
            .map_err(|_| "音频控制队列不可用。".into())
    }
    pub fn start(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if !self.enabled || !self.host || !matches!(self.phase, Phase::Idle) {
            return Ok(());
        }
        self.generation = self.generation.checked_add(1).ok_or("音频代次已耗尽。")?;
        self.delivery = MediaDelivery::new(0);
        self.last_sent = None;
        Self::send(
            control,
            VideoControl::AudioStart {
                generation: self.generation,
            },
        )?;
        self.phase = Phase::Negotiating(Instant::now());
        Ok(())
    }
    pub fn stop(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if self.host && !matches!(self.phase, Phase::Idle) {
            Self::send(
                control,
                VideoControl::AudioStop {
                    generation: self.generation,
                },
            )?;
            self.clear();
        }
        Ok(())
    }
    fn clear(&mut self) {
        self.source = None;
        self.output = None;
        self.outbound = None;
        self.phase = Phase::Idle;
        self.received = 0;
        self.reported = 0;
        self.delivery = MediaDelivery::new(0);
        self.last_sent = None;
        self.error = None;
    }
    fn fail(
        &mut self,
        detail: String,
        control: &mpsc::Sender<VideoControl>,
    ) -> Result<(), VideoError> {
        let detail: String = detail
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        let detail = if detail.is_empty() {
            "音频设备不可用。".into()
        } else {
            detail
        };
        self.clear();
        self.phase = Phase::Failed;
        self.error = Some(detail.clone());
        Self::send(
            control,
            VideoControl::AudioFailure {
                generation: self.generation,
                detail,
            },
        )
    }
    pub fn retry(&mut self, control: &mpsc::Sender<VideoControl>) -> Result<(), VideoError> {
        if !self.enabled {
            return Err("会话未获声音授权。".into());
        }
        if self.host {
            self.stop(control)?;
            self.start(control)
        } else {
            Self::send(
                control,
                VideoControl::AudioRetry {
                    generation: self.generation,
                },
            )
        }
    }
    pub fn control(&mut self, message: VideoControl) -> Result<(), VideoError> {
        match &message {
            VideoControl::AudioGrant => {
                if self.host || !self.request_pending {
                    return Err("声音授权缺少请求或角色无效。".into());
                }
                self.request_pending = false;
                self.enabled = true;
                return Ok(());
            }
            VideoControl::AudioDenied => {
                if self.host || !self.request_pending {
                    return Err("声音拒绝缺少请求或角色无效。".into());
                }
                self.request_pending = false;
                return Ok(());
            }
            VideoControl::AudioRequest => {
                return Err("声音请求只能由受控端处理。".into());
            }
            _ => {}
        }
        if !self.enabled {
            return Err("会话未获系统声音授权。".into());
        }
        if matches!(
            message,
            VideoControl::AudioStart { generation: 0 }
                | VideoControl::AudioReady { generation: 0 }
                | VideoControl::AudioStop { generation: 0 }
        ) {
            return Err("音频代次无效。".into());
        }
        match message {
            VideoControl::AudioFailure { generation, detail }
                if generation == self.generation && generation > 0 =>
            {
                if detail.is_empty() || detail.len() > 1024 || detail.chars().any(char::is_control)
                {
                    return Err("音频错误消息无效。".into());
                }
                if !matches!(self.phase, Phase::Idle) {
                    self.clear();
                    self.phase = Phase::Failed;
                    self.error = Some(detail);
                }
            }
            VideoControl::AudioStart { generation }
                if !self.host
                    && generation > self.generation
                    && matches!(self.phase, Phase::Idle) =>
            {
                self.generation = generation;
                self.output = Some(Playback::start()?);
                self.phase = Phase::Opening(Instant::now());
            }
            VideoControl::AudioReady { generation }
                if self.host
                    && generation == self.generation
                    && matches!(self.phase, Phase::Negotiating(_)) =>
            {
                self.source = Some(self.hub.subscribe()?);
                self.phase = Phase::Active;
            }
            VideoControl::AudioReady { generation }
                if self.host
                    && generation == self.generation
                    && matches!(self.phase, Phase::Idle | Phase::Failed) => {}
            VideoControl::AudioStop { generation }
                if !self.host && generation == self.generation =>
            {
                self.clear();
                self.enabled = false;
            }
            VideoControl::AudioReady { generation }
            | VideoControl::AudioStop { generation }
            | VideoControl::AudioFailure { generation, .. }
                if generation < self.generation => {}
            _ => return Err("音频控制角色或代次无效。".into()),
        }
        Ok(())
    }
    pub async fn event(&mut self) -> Event {
        let ready = self.outbound.as_ref().map(|p| p.ready);
        tokio::select! {
            frame=async {match &mut self.source {Some(source)=>source.receive().await,None=>std::future::pending().await}}=>Event::Captured(frame),
            result=async {match &mut self.output {Some(output)=>output.events.recv().await,None=>std::future::pending().await}}=>Event::Output(result),
            _=async {match ready {Some(at)=>tokio::time::sleep_until(at.into()).await,None=>std::future::pending().await}}=>Event::Send,
        }
    }
    pub async fn handle(
        &mut self,
        event: Event,
        gate: &BulkGate,
        link: &MediaLink,
        control: &mpsc::Sender<VideoControl>,
    ) -> Result<(), VideoError> {
        match event {
            Event::Captured(Err(error)) => self.fail(error, control)?,
            Event::Captured(Ok(frame)) => {
                let mut bytes = Vec::with_capacity(12 + frame.packet.data.len());
                bytes.extend_from_slice(&self.generation.to_be_bytes());
                bytes.extend_from_slice(&frame.packet.sequence.to_be_bytes());
                bytes.extend_from_slice(&frame.packet.data);
                self.outbound = Some(Pending {
                    bytes: bytes.into(),
                    sequence: frame.packet.sequence,
                    ready: Instant::now(),
                    deadline: frame.at + Duration::from_millis(60),
                });
            }
            Event::Output(Some(Ok(())))
                if !self.host && matches!(self.phase, Phase::Opening(_)) =>
            {
                Self::send(
                    control,
                    VideoControl::AudioReady {
                        generation: self.generation,
                    },
                )?;
                self.phase = Phase::Active;
            }
            Event::Output(Some(Err(error))) => self.fail(error, control)?,
            Event::Output(_) => self.fail("音频播放工作线程已结束。".into(), control)?,
            Event::Send => {
                let pending = self.outbound.as_mut().ok_or("音频发送状态缺失。")?;
                match gate
                    .media_ready(
                        pending.bytes.len() + link.wire_overhead(),
                        Instant::now(),
                        pending.deadline,
                    )
                    .map_err(|e| e.to_string())?
                {
                    Admission::Ready => {
                        let pending = self.outbound.take().unwrap();
                        link.send(Purpose::Audio, &pending.bytes).await?;
                        self.sent(pending.sequence, Instant::now());
                    }
                    Admission::Wait(at) => pending.ready = at,
                    Admission::Expired => self.outbound = None,
                }
            }
        }
        Ok(())
    }
    pub fn receive(&mut self, bytes: Bytes, now: Instant) -> Result<(), VideoError> {
        if !self.enabled || self.host || bytes.len() <= 4 {
            // Media is best-effort: an audio datagram can still be in flight
            // while the in-session grant is being processed. Ending the desktop
            // session because one packet arrived early would be a self-inflicted
            // outage, so an unauthorized or truncated packet is dropped.
            return Ok(());
        }
        let generation = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        if generation == 0 {
            return Err("音频代次无效。".into());
        }
        if generation < self.generation
            || generation == self.generation && matches!(self.phase, Phase::Idle | Phase::Failed)
        {
            return Ok(());
        }
        if generation != self.generation || !self.active() {
            // Same race for a newer generation: drop until AudioStart lands.
            return Ok(());
        }
        let packet = Packet::parse(bytes.slice(4..)).map_err(|e| e.to_string())?;
        self.received = self.received.max(packet.sequence);
        // Muting is local playback policy; the authorization itself is unchanged.
        if self.muted {
            return Ok(());
        }
        self.output
            .as_ref()
            .ok_or("音频播放资源缺失。")?
            .push(packet, now)?;
        Ok(())
    }
    pub fn acknowledge(&mut self, generation: u32, sequence: u64) -> Result<(), VideoError> {
        if generation == 0 {
            return Err("音频回执代次无效。".into());
        }
        if !self.enabled || !self.host {
            return Err("音频回执未授权。".into());
        }
        if generation < self.generation
            || generation == self.generation && matches!(self.phase, Phase::Idle | Phase::Failed)
        {
            return Ok(());
        }
        if !self.enabled || !self.host || generation != self.generation || !self.active() {
            return Err("音频回执角色或代次无效。".into());
        }
        self.delivery.acknowledge(Some(sequence), Instant::now())
    }
    fn sent(&mut self, sequence: u64, now: Instant) {
        // The last 20-ms sound may be lost just before a silent endpoint stops
        // producing packets. Idle audio must not restart a healthy desktop.
        if self
            .last_sent
            .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(1))
        {
            self.delivery = MediaDelivery::new(sequence.saturating_sub(1));
        }
        self.delivery.sent(sequence, now);
        self.last_sent = Some(now);
    }
    pub fn report(
        &mut self,
        now: Instant,
        control: &mpsc::Sender<VideoControl>,
    ) -> Result<Option<VideoFeedback>, VideoError> {
        match self.phase {
            Phase::Negotiating(at) | Phase::Opening(at)
                if now.saturating_duration_since(at) > Duration::from_secs(10) =>
            {
                self.fail("音频设备配置确认超时。".into(), control)?;
            }
            Phase::Active
                if self.host
                    && self.last_sent.is_some_and(|at| {
                        now.saturating_duration_since(at) <= Duration::from_secs(1)
                    }) =>
            {
                self.delivery.check(now)?
            }
            _ => {}
        }
        if !self.host
            && self.active()
            && self.received > self.reported
            && now.duration_since(self.report_at) >= Duration::from_millis(50)
        {
            self.reported = self.received;
            self.report_at = now;
            return Ok(Some(VideoFeedback::AudioAck {
                generation: self.generation,
                sequence: self.received,
            }));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The session-scoped audio authority is driven through these five calls by
    /// the video runtime. Pin the state transitions so a rewrite of the runtime
    /// cannot silently change when audio becomes enabled, muted or revoked.
    #[test]
    fn in_session_authority_follows_request_grant_deny_and_revoke() {
        let (control, mut messages) = mpsc::channel(8);
        // A viewer that connected without audio may ask for it once.
        let mut viewer = Audio::new(AudioHub::default(), false, false);
        assert!(!viewer.enabled());
        viewer.request(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioRequest)
        ));
        viewer.request(&control).unwrap();
        assert!(
            messages.try_recv().is_err(),
            "a duplicate request is not resent"
        );
        // Only the in-session grant enables playback; framing never does.
        viewer.control(VideoControl::AudioGrant).unwrap();
        assert!(viewer.enabled());
        viewer.set_muted(true);
        viewer.set_muted(false);
        // The host authorizes, then revokes; revoking disables the stream too.
        let mut host = Audio::new(AudioHub::default(), false, true);
        host.authorize(&control).unwrap();
        assert!(host.enabled());
        assert!(matches!(messages.try_recv(), Ok(VideoControl::AudioGrant)));
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStart { .. })
        ));
        host.revoke(&control).unwrap();
        assert!(!host.enabled());
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStop { .. })
        ));
        // A denial reaches the viewer without enabling anything.
        let mut denied = Audio::new(AudioHub::default(), false, false);
        denied.request(&control).unwrap();
        let _ = messages.try_recv();
        denied.control(VideoControl::AudioDenied).unwrap();
        assert!(!denied.enabled());
        assert!(
            denied
                .receive(Bytes::from_static(&[0u8; 16]), Instant::now())
                .is_ok(),
            "unauthorized audio is ignored, never fatal"
        );
    }
    #[test]
    fn audio_device_failure_releases_its_budget_and_retry_preserves_authorization() {
        let (control, mut messages) = mpsc::channel(8);
        let mut host = Audio::new(AudioHub::default(), true, true);
        host.phase = Phase::Active;
        host.generation = 1;
        host.fail("device is gone".into(), &control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioFailure { generation: 1, .. })
        ));
        assert!(!host.active());
        host.control(VideoControl::AudioReady { generation: 1 })
            .unwrap();
        assert!(
            host.source.is_none(),
            "a late ready after failure cannot reopen capture"
        );
        assert_eq!(host.wire_rate(100), 0);
        assert!(host.status().unwrap().contains("device is gone"));
        host.retry(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStop { generation: 1 })
        ));
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStart { generation: 2 })
        ));
        assert!(
            host.source.is_none(),
            "reopening capture still requires the receiver's ready message"
        );
        let mut viewer = Audio::new(AudioHub::default(), true, false);
        viewer.generation = 1;
        viewer.phase = Phase::Active;
        viewer
            .control(VideoControl::AudioFailure {
                generation: 1,
                detail: "device is gone".into(),
            })
            .unwrap();
        viewer.retry(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioRetry { generation: 1 })
        ));
        let mut denied = Audio::new(AudioHub::default(), false, true);
        assert!(denied.retry(&control).is_err());
        assert!(messages.try_recv().is_err());
    }
    #[test]
    fn silent_audio_expires_without_restarting_a_healthy_desktop() {
        let (control, _messages) = mpsc::channel(8);
        let mut audio = Audio::new(AudioHub::default(), true, true);
        audio.phase = Phase::Active;
        audio.generation = 1;
        let start = Instant::now();
        audio.sent(1, start);
        assert!(
            audio
                .report(start + Duration::from_secs(6), &control)
                .is_ok()
        );
        audio.sent(2, start + Duration::from_secs(7));
        assert!(
            audio
                .report(start + Duration::from_secs(7), &control)
                .is_ok()
        );
        for i in 1..=6 {
            audio.sent(2 + i, start + Duration::from_secs(7 + i));
        }
        assert!(matches!(
            audio.report(start + Duration::from_secs(13), &control),
            Err(VideoError::Unavailable(_))
        ));
        audio.clear();
        audio.acknowledge(1, 8).unwrap();
        let mut viewer = Audio::new(AudioHub::default(), true, false);
        viewer.generation = 1;
        let mut late = vec![0; 16];
        late[..4].copy_from_slice(&1u32.to_be_bytes());
        viewer.receive(late.into(), Instant::now()).unwrap();
        assert!(viewer.output.is_none());
    }
    #[test]
    fn audio_requires_grant_and_cancelled_start_does_not_open_capture() {
        let (control, mut messages) = mpsc::channel(8);
        let mut denied = Audio::new(AudioHub::default(), false, true);
        assert!(
            denied
                .control(VideoControl::AudioReady { generation: 1 })
                .is_err()
        );
        denied.start(&control).unwrap();
        assert!(messages.try_recv().is_err());
        let mut host = Audio::new(AudioHub::default(), true, true);
        host.start(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStart { generation: 1 })
        ));
        host.stop(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStop { generation: 1 })
        ));
        host.control(VideoControl::AudioReady { generation: 1 })
            .unwrap();
        assert!(host.source.is_none());
        assert!(
            host.control(VideoControl::AudioReady { generation: 2 })
                .is_err()
        );
        host.start(&control).unwrap();
        assert!(matches!(
            messages.try_recv(),
            Ok(VideoControl::AudioStart { generation: 2 })
        ));
        host.control(VideoControl::AudioReady { generation: 1 })
            .unwrap();
        assert!(host.source.is_none());
        let mut viewer = Audio::new(AudioHub::default(), true, false);
        assert!(viewer.acknowledge(1, 1).is_err());
        assert!(
            viewer
                .receive(Bytes::from_static(&[0; 16]), Instant::now())
                .is_err()
        );
    }
}
