//! One transfer state shared by the executor and application. Cancellation and
//! commit compete under the watch channel's write lock, never as two decisions.
use super::FileError;
use std::future::Future;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Transferring,
    Cancelling,
    Committing,
    Completed,
    Cancelled,
    Failed,
}
impl Phase {
    pub fn finished(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
    pub fn cancellable(self) -> bool {
        matches!(self, Self::Preparing | Self::Transferring)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    /// Payload bytes processed locally; completion still requires a commit.
    pub processed: u64,
    pub total: Option<u64>,
}
#[derive(Clone)]
/// Create a fresh state for each operation; clones are cancellation handles.
pub struct Transfer(watch::Sender<Progress>);
impl Default for Transfer {
    fn default() -> Self {
        Self(
            watch::channel(Progress {
                phase: Phase::Preparing,
                processed: 0,
                total: None,
            })
            .0,
        )
    }
}
impl Transfer {
    pub fn progress(&self) -> Progress {
        self.0.borrow().clone()
    }
    pub fn cancel(&self) -> bool {
        self.0.send_if_modified(|p| {
            if p.phase.cancellable() {
                p.phase = Phase::Cancelling;
                true
            } else {
                false
            }
        })
    }
    pub(super) fn advance(&self, processed: u64, total: u64) {
        self.0.send_if_modified(|p| {
            if !p.phase.cancellable() {
                return false;
            }
            p.phase = Phase::Transferring;
            p.processed = processed;
            p.total = Some(total);
            true
        });
    }
    pub(super) fn begin_commit(&self) -> Result<(), FileError> {
        if self.0.send_if_modified(|p| {
            if p.phase.cancellable() {
                p.phase = Phase::Committing;
                true
            } else {
                false
            }
        }) {
            Ok(())
        } else {
            Err(FileError::Cancelled)
        }
    }
    pub(crate) fn finish(&self, success: bool) {
        self.0.send_if_modified(|p| {
            if p.phase.finished() {
                return false;
            }
            p.phase = if p.phase == Phase::Cancelling {
                Phase::Cancelled
            } else if success {
                Phase::Completed
            } else {
                Phase::Failed
            };
            true
        });
    }
    pub(super) async fn run(
        &self,
        operation: impl Future<Output = Result<u64, FileError>>,
    ) -> Result<u64, FileError> {
        if self.progress().phase.finished() {
            return Err(FileError::Protocol);
        }
        let mut changed = self.0.subscribe();
        let cancelled = async {
            loop {
                if changed.borrow_and_update().phase == Phase::Cancelling {
                    return;
                }
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        let result = tokio::select! {
            biased;
            _=cancelled=>Err(FileError::Cancelled),
            result=operation=>result,
        };
        self.finish(result.is_ok());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_and_commit_are_mutually_exclusive() {
        for _ in 0..128 {
            let transfer = Transfer::default();
            let commit = transfer.clone();
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let ready = start.clone();
            let worker = std::thread::spawn(move || {
                ready.wait();
                commit.begin_commit().is_ok()
            });
            start.wait();
            let cancelled = transfer.cancel();
            assert_ne!(worker.join().unwrap(), cancelled);
            transfer.finish(true);
            assert_eq!(
                transfer.progress().phase,
                if cancelled {
                    Phase::Cancelled
                } else {
                    Phase::Completed
                }
            );
            assert!(!transfer.cancel());
        }
    }
}
