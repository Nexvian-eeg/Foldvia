//! Relay byte forwarding and aggregate accounting. No identity or admission decisions.
use foldvia_transport::TransportError;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};
use tokio::io::AsyncWrite;

#[derive(Default)]
pub(super) struct Traffic {
    reliable: AtomicU64,
    media: AtomicU64,
    rejected: AtomicU64,
    udp: AtomicU64,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct TrafficSnapshot {
    pub udp_forwarded_bytes: u64,
    /// Bootstrap stream writes plus reliable carrier UDP payloads, both directions.
    /// Carrier payloads include QUIC retransmissions; this is not acknowledged file data.
    pub reliable_forwarded_bytes: u64,
    /// Non-reliable native payloads, including media, feedback and path control.
    pub media_forwarded_bytes: u64,
    /// Recognized relay packets rejected by address, purpose, session or authentication.
    pub media_rejected_datagrams: u64,
}
impl Traffic {
    pub(super) fn snapshot(&self) -> TrafficSnapshot {
        TrafficSnapshot {
            udp_forwarded_bytes: self.udp.load(Ordering::Relaxed),
            reliable_forwarded_bytes: self.reliable.load(Ordering::Relaxed),
            media_forwarded_bytes: self.media.load(Ordering::Relaxed),
            media_rejected_datagrams: self.rejected.load(Ordering::Relaxed),
        }
    }
    pub(super) fn media_forwarded(&self, bytes: usize, purpose: foldvia_transport::udp::Purpose) {
        self.udp.fetch_add(bytes as u64, Ordering::Relaxed);
        if purpose == foldvia_transport::udp::Purpose::Reliable {
            self.reliable.fetch_add(bytes as u64, Ordering::Relaxed);
            return;
        }
        self.media.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub(super) fn media_rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }
}
struct Counted<W> {
    writer: W,
    traffic: Arc<Traffic>,
}
impl<W: AsyncWrite + Unpin> AsyncWrite for Counted<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.writer).poll_write(cx, bytes);
        if let Poll::Ready(Ok(n)) = &result {
            self.traffic
                .reliable
                .fetch_add(*n as u64, Ordering::Relaxed);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}
pub(super) async fn bridge(
    (at, mut ar): super::Stream,
    (bt, mut br): super::Stream,
    priority: i32,
    traffic: Arc<Traffic>,
) -> Result<(), TransportError> {
    at.set_priority(priority)
        .map_err(|e| TransportError::Connection(e.to_string()))?;
    bt.set_priority(priority)
        .map_err(|e| TransportError::Connection(e.to_string()))?;
    let mut at = Counted {
        writer: at,
        traffic: traffic.clone(),
    };
    let mut bt = Counted {
        writer: bt,
        traffic,
    };
    let a = async {
        tokio::io::copy(&mut ar, &mut bt).await?;
        bt.writer
            .finish()
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    let b = async {
        tokio::io::copy(&mut br, &mut at).await?;
        at.writer
            .finish()
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    tokio::try_join!(a, b)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    #[tokio::test]
    async fn partial_writes_are_counted_even_when_copy_is_cancelled() {
        let traffic = Arc::new(Traffic::default());
        let (writer, _reader) = tokio::io::duplex(7);
        let mut writer = Counted {
            writer,
            traffic: traffic.clone(),
        };
        // The first seven bytes fit; the rest wait on backpressure until cancellation.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                writer.write_all(&[1; 32])
            )
            .await
            .is_err()
        );
        assert_eq!(traffic.snapshot().reliable_forwarded_bytes, 7);
        traffic.media_forwarded(100, foldvia_transport::udp::Purpose::Media);
        traffic.media_rejected();
        assert_eq!(traffic.snapshot().media_forwarded_bytes, 100);
        assert_eq!(traffic.snapshot().media_rejected_datagrams, 1);
    }
}
