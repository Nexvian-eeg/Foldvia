//! Real filesystem operations, streaming encrypted transfer, and atomic commit.
use crate::bulk::BulkGate;
use foldvia_protocol::{MAX_CONTROL_BYTES, Permissions, files::*, signaling::Secret};
use foldvia_transport::{TransportError, records::SecureStream};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
const MAX_PATH_BYTES: usize = 8192;
mod transfer;
pub use transfer::{Phase as TransferPhase, Progress as TransferProgress, Transfer};

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("文件传输已取消")]
    Cancelled,
    #[error("上传提交结果未确认，远端可能已保存；请先检查远端文件：{0}")]
    CommitUncertain(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("file permission is not granted")]
    Permission,
    #[error("invalid file operation or response")]
    Protocol,
    #[error("transfer size or SHA-256 mismatch")]
    Integrity,
    #[error("remote file operation: {0}")]
    Remote(String),
}
fn local_path(value: &str) -> Result<PathBuf, FileError> {
    if value.len() > MAX_PATH_BYTES || value.contains('\0') {
        return Err(FileError::Protocol);
    }
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(FileError::Protocol);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
        {
            return Err(FileError::Protocol);
        }
        for component in path.components() {
            if let Component::Normal(name) = component {
                let name = name.to_str().ok_or(FileError::Protocol)?;
                let stem = name
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim_end()
                    .to_ascii_uppercase();
                if name.contains(':')
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || ["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(prefix).is_some_and(|n| {
                            matches!(
                                n,
                                "1" | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
                {
                    return Err(FileError::Protocol);
                }
            }
        }
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(FileError::Protocol);
    }
    Ok(path)
}
fn child(path: &str, name: &str) -> Result<PathBuf, FileError> {
    validate_name(name)?;
    local_path(&display(&local_path(path)?.join(name))?)
}
fn validate_name(name: &str) -> Result<(), FileError> {
    if name.is_empty()
        || name.len() > 1024
        || name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\' || c == ':')
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
    {
        return Err(FileError::Protocol);
    }
    Ok(())
}
/// Build a destination in the selected peer directory, using only a local leaf.
pub fn upload_path(remote_directory: &str, source: &Path) -> Result<String, FileError> {
    local_path(&display(source)?)?;
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(FileError::Protocol)?;
    remote_child(remote_directory, name)
}
/// Join a peer path without interpreting it using the controller's OS rules.
/// Windows verbatim paths require backslashes, including on a Linux viewer.
pub fn remote_child(remote_directory: &str, name: &str) -> Result<String, FileError> {
    validate_name(name)?;
    if remote_directory.is_empty()
        || remote_directory.len() > MAX_PATH_BYTES
        || remote_directory.contains('\0')
    {
        return Err(FileError::Protocol);
    }
    let separator = if remote_directory.starts_with('/') {
        '/'
    } else {
        '\\'
    };
    let target = format!(
        "{}{separator}{name}",
        remote_directory.trim_end_matches(['/', '\\'])
    );
    if target.len() > MAX_PATH_BYTES {
        return Err(FileError::Protocol);
    }
    Ok(target)
}
/// The peer cannot turn a chosen local directory into an arbitrary local path.
pub fn download_path(local_directory: &Path, remote: &str) -> Result<PathBuf, FileError> {
    child(
        &display(local_directory)?,
        if remote.starts_with('/') {
            remote.rsplit('/').next()
        } else {
            remote.rsplit(['/', '\\']).next()
        }
        .ok_or(FileError::Protocol)?,
    )
}
fn display(path: &Path) -> Result<String, FileError> {
    path.to_str().map(String::from).ok_or(FileError::Protocol)
}
struct Listing {
    path: String,
    token: [u8; 32],
    iterator: std::fs::ReadDir,
    next: Option<std::fs::DirEntry>,
}
#[derive(Default)]
pub struct FileService {
    listing: Option<Listing>,
}
impl FileService {
    pub async fn serve(
        mut self,
        mut stream: SecureStream,
        permission: Permissions,
        gate: Arc<BulkGate>,
    ) -> Result<(), FileError> {
        if !permission.files {
            return Err(FileError::Permission);
        }
        loop {
            let command = receive_control::<FileCommand>(&mut stream).await?;
            match command {
                FileCommand::Upload { path, bytes } => {
                    if let Err(error) = upload(&mut stream, &path, bytes).await {
                        let _ = send_control(
                            &mut stream,
                            &FileReply::Error {
                                message: error.to_string(),
                            },
                        )
                        .await;
                        return Err(error);
                    }
                }
                FileCommand::Download { path } => {
                    if let Err(error) = download(&mut stream, &gate, &path).await {
                        let _ = send_control(
                            &mut stream,
                            &FileReply::Error {
                                message: error.to_string(),
                            },
                        )
                        .await;
                        return Err(error);
                    }
                }
                command => {
                    // Metadata operations can enumerate slow disks or delete directories;
                    // they never block the control/heartbeat/media executor.
                    let (service, result) = tokio::task::spawn_blocking(move || {
                        let result = self.metadata(command);
                        (self, result)
                    })
                    .await
                    .map_err(|_| FileError::Protocol)?;
                    self = service;
                    let reply = match result {
                        Ok(reply) => reply,
                        Err(error) => FileReply::Error {
                            message: error.to_string(),
                        },
                    };
                    send_control(&mut stream, &reply).await?;
                }
            }
        }
    }
    fn metadata(&mut self, command: FileCommand) -> Result<FileReply, FileError> {
        match command {
            FileCommand::Roots => Ok(FileReply::Roots {
                paths: foldvia_platform::filesystem::roots()
                    .map_err(|e| FileError::Remote(e.to_string()))?,
            }),
            FileCommand::Desktop => Ok(FileReply::Desktop {
                path: display(
                    &foldvia_platform::filesystem::desktop()
                        .map_err(|e| FileError::Remote(e.to_string()))?,
                )?,
            }),
            FileCommand::List { path, cursor } => {
                let mut listing = match cursor {
                    Some(token) => {
                        let current = self.listing.take().ok_or(FileError::Protocol)?;
                        if current.path != path || current.token != token.0 {
                            return Err(FileError::Protocol);
                        }
                        current
                    }
                    None => Listing {
                        iterator: std::fs::read_dir(local_path(&path)?)?,
                        path: path.clone(),
                        token: Secret::random().0,
                        next: None,
                    },
                };
                let mut entries = Vec::new();
                while entries.len() < PAGE_ENTRIES {
                    let entry = match listing.next.take() {
                        Some(entry) => entry,
                        None => match listing.iterator.next() {
                            Some(entry) => entry?,
                            None => break,
                        },
                    };
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| FileError::Protocol)?;
                    let metadata = entry.metadata()?;
                    entries.push(FileEntry {
                        name,
                        directory: metadata.is_dir(),
                        bytes: metadata.len(),
                        modified_unix: metadata
                            .modified()?
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                    });
                }
                listing.next = listing.iterator.next().transpose()?;
                let cursor = if listing.next.is_some() {
                    let token = Secret::random();
                    listing.token = token.0;
                    self.listing = Some(listing);
                    Some(token)
                } else {
                    None
                };
                Ok(FileReply::Directory {
                    path,
                    entries,
                    cursor,
                })
            }
            FileCommand::CreateDirectory { path, name } => {
                std::fs::create_dir(child(&path, &name)?)?;
                Ok(FileReply::Ok)
            }
            FileCommand::Rename { path, name } => {
                let old = local_path(&path)?;
                let parent = old.parent().ok_or(FileError::Protocol)?;
                let new = child(&display(parent)?, &name)?;
                foldvia_platform::filesystem::rename_no_replace(&old, &new)
                    .map_err(|e| FileError::Remote(e.to_string()))?;
                Ok(FileReply::Ok)
            }
            FileCommand::Delete { path, recursive } => {
                let path = local_path(&path)?;
                if path.parent().is_none() {
                    return Err(FileError::Protocol);
                }
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    if recursive {
                        std::fs::remove_dir_all(path)?;
                    } else {
                        std::fs::remove_dir(path)?;
                    }
                } else {
                    std::fs::remove_file(path)?;
                }
                Ok(FileReply::Ok)
            }
            _ => Err(FileError::Protocol),
        }
    }
}
async fn receive_draft(destination: &Path) -> Result<tempfile::NamedTempFile, FileError> {
    if tokio::fs::try_exists(destination).await? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "目标已存在，不会覆盖。",
        )
        .into());
    }
    let parent = destination
        .parent()
        .ok_or(FileError::Protocol)?
        .to_path_buf();
    tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(".foldvia-")
            .tempfile_in(parent)
    })
    .await
    .map_err(|_| FileError::Protocol)?
    .map_err(FileError::from)
}
async fn upload(stream: &mut SecureStream, path: &str, bytes: u64) -> Result<(), FileError> {
    let destination = local_path(path)?;
    let draft = receive_draft(&destination).await?;
    let mut output = tokio::fs::File::from_std(draft.as_file().try_clone()?);
    send_control(stream, &FileReply::Ready { bytes }).await?;
    let mut written = 0u64;
    let mut hash = Sha256::new();
    while written < bytes {
        let block = receive_data(stream).await?;
        if block.is_empty() || block.len() as u64 > bytes - written {
            return Err(FileError::Integrity);
        }
        output.write_all(&block).await?;
        hash.update(&block);
        written += block.len() as u64;
    }
    let FileCommand::Commit { sha256 } = receive_control(stream).await? else {
        return Err(FileError::Protocol);
    };
    if <[u8; 32]>::from(hash.finalize()) != sha256 {
        return Err(FileError::Integrity);
    }
    output.sync_all().await?;
    drop(output);
    tokio::task::spawn_blocking(move || draft.persist_noclobber(destination).map_err(|e| e.error))
        .await
        .map_err(|_| FileError::Protocol)??;
    send_control(stream, &FileReply::Complete { bytes, sha256 }).await?;
    Ok(())
}
async fn download(stream: &mut SecureStream, gate: &BulkGate, path: &str) -> Result<(), FileError> {
    let mut input = tokio::fs::File::open(local_path(path)?).await?;
    let metadata = input.metadata().await?;
    if !metadata.is_file() {
        return Err(FileError::Protocol);
    }
    let bytes = metadata.len();
    let mut left = bytes;
    let mut hash = Sha256::new();
    send_control(stream, &FileReply::Ready { bytes }).await?;
    let mut block = vec![DATA_TAG; MAX_CONTROL_BYTES];
    while left > 0 {
        let n = input
            .read(&mut block[1..1 + (left as usize).min(MAX_CONTROL_BYTES - 1)])
            .await?;
        if n == 0 {
            return Err(FileError::Integrity);
        }
        gate.acquire(n).await.map_err(|_| FileError::Protocol)?;
        stream.sender.send(&block[..n + 1]).await?;
        hash.update(&block[1..n + 1]);
        left -= n as u64;
    }
    send_control(
        stream,
        &FileReply::Complete {
            bytes,
            sha256: hash.finalize().into(),
        },
    )
    .await?;
    Ok(())
}
pub struct FileClient {
    stream: SecureStream,
    gate: Arc<BulkGate>,
}
impl Drop for FileClient {
    fn drop(&mut self) {
        self.stream.abort();
    }
}
impl FileClient {
    pub fn new(stream: SecureStream, gate: Arc<BulkGate>) -> Self {
        Self { stream, gate }
    }
    pub async fn command(&mut self, command: &FileCommand) -> Result<FileReply, FileError> {
        send_control(&mut self.stream, command).await?;
        let reply: FileReply = receive_control(&mut self.stream).await?;
        if let FileReply::Error { message } = reply {
            return Err(FileError::Remote(message));
        }
        let valid = match (command, &reply) {
            (FileCommand::Roots, FileReply::Roots { .. })
            | (FileCommand::Desktop, FileReply::Desktop { .. })
            | (
                FileCommand::CreateDirectory { .. }
                | FileCommand::Rename { .. }
                | FileCommand::Delete { .. },
                FileReply::Ok,
            )
            | (FileCommand::Download { .. }, FileReply::Ready { .. }) => true,
            (
                FileCommand::List { path, .. },
                FileReply::Directory {
                    path: actual,
                    entries,
                    ..
                },
            ) => path == actual && entries.len() <= PAGE_ENTRIES,
            (FileCommand::Upload { bytes, .. }, FileReply::Ready { bytes: actual }) => {
                bytes == actual
            }
            (FileCommand::Commit { sha256 }, FileReply::Complete { sha256: actual, .. }) => {
                sha256 == actual
            }
            _ => false,
        };
        if !valid {
            return Err(FileError::Protocol);
        }
        Ok(reply)
    }
    pub async fn upload(&mut self, source: &Path, destination: String) -> Result<u64, FileError> {
        self.upload_monitored(source, destination, &Transfer::default())
            .await
    }
    pub async fn upload_monitored(
        &mut self,
        source: &Path,
        destination: String,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        self.upload_at(source, Some(destination), transfer).await
    }
    /// A local drop gesture selects the file; only the peer's desktop directory
    /// is resolved remotely. Uses the same cancellation and atomic upload path.
    pub async fn upload_to_desktop_monitored(
        &mut self,
        source: &Path,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        self.upload_at(source, None, transfer).await
    }
    async fn upload_at(
        &mut self,
        source: &Path,
        destination: Option<String>,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        let result = transfer
            .run(async {
                let destination = match destination {
                    Some(path) => path,
                    None => {
                        let FileReply::Desktop { path } =
                            self.command(&FileCommand::Desktop).await?
                        else {
                            return Err(FileError::Protocol);
                        };
                        upload_path(&path, source)?
                    }
                };
                self.upload_body(source, destination, transfer).await
            })
            .await;
        if matches!(result, Err(FileError::Cancelled)) {
            self.stream.abort();
        }
        result
    }
    async fn upload_body(
        &mut self,
        source: &Path,
        destination: String,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        let source = local_path(&display(source)?)?;
        let mut input = tokio::fs::File::open(source).await?;
        let meta = input.metadata().await?;
        if !meta.is_file() {
            return Err(FileError::Protocol);
        }
        let bytes = meta.len();
        transfer.advance(0, bytes);
        if !matches!(self.command(&FileCommand::Upload {path:destination,bytes}).await?,FileReply::Ready {bytes:n} if n==bytes)
        {
            return Err(FileError::Protocol);
        }
        let mut block = vec![DATA_TAG; MAX_CONTROL_BYTES];
        let mut left = bytes;
        let mut hash = Sha256::new();
        while left > 0 {
            let n = input
                .read(&mut block[1..1 + (left as usize).min(MAX_CONTROL_BYTES - 1)])
                .await?;
            if n == 0 {
                return Err(FileError::Integrity);
            }
            self.gate
                .acquire(n)
                .await
                .map_err(|_| FileError::Protocol)?;
            self.stream.sender.send(&block[..n + 1]).await?;
            hash.update(&block[1..n + 1]);
            left -= n as u64;
            transfer.advance(bytes - left, bytes);
        }
        let sha256 = hash.finalize().into();
        transfer.begin_commit()?;
        let complete = self
            .command(&FileCommand::Commit { sha256 })
            .await
            .map_err(|e| match e {
                FileError::Remote(_) => e,
                other => FileError::CommitUncertain(other.to_string()),
            })?;
        if !matches!(complete,FileReply::Complete {bytes:n,sha256:digest} if n==bytes && digest==sha256)
        {
            return Err(FileError::CommitUncertain(FileError::Integrity.to_string()));
        }
        Ok(bytes)
    }
    pub async fn download(&mut self, source: String, destination: &Path) -> Result<u64, FileError> {
        self.download_monitored(source, destination, &Transfer::default())
            .await
    }
    pub async fn download_monitored(
        &mut self,
        source: String,
        destination: &Path,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        let result = transfer
            .run(self.download_body(source, destination, transfer))
            .await;
        if matches!(result, Err(FileError::Cancelled)) {
            self.stream.abort();
        }
        result
    }
    async fn download_body(
        &mut self,
        source: String,
        destination: &Path,
        transfer: &Transfer,
    ) -> Result<u64, FileError> {
        let destination = local_path(&display(destination)?)?;
        let draft = receive_draft(&destination).await?;
        let mut output = tokio::fs::File::from_std(draft.as_file().try_clone()?);
        let FileReply::Ready { bytes } = self
            .command(&FileCommand::Download { path: source })
            .await?
        else {
            return Err(FileError::Protocol);
        };
        transfer.advance(0, bytes);
        let mut hash = Sha256::new();
        let mut left = bytes;
        while left > 0 {
            let block = receive_data(&mut self.stream).await?;
            if block.is_empty() || block.len() as u64 > left {
                return Err(FileError::Integrity);
            }
            output.write_all(&block).await?;
            hash.update(&block);
            left -= block.len() as u64;
            transfer.advance(bytes - left, bytes);
        }
        let FileReply::Complete {
            bytes: count,
            sha256,
        } = receive_control(&mut self.stream).await?
        else {
            return Err(FileError::Protocol);
        };
        if count != bytes || <[u8; 32]>::from(hash.finalize()) != sha256 {
            return Err(FileError::Integrity);
        }
        output.sync_all().await?;
        drop(output);
        transfer.begin_commit()?;
        tokio::task::spawn_blocking(move || {
            draft.persist_noclobber(destination).map_err(|e| e.error)
        })
        .await
        .map_err(|_| FileError::Protocol)??;
        Ok(bytes)
    }
}

async fn send_control<T: serde::Serialize>(
    stream: &mut SecureStream,
    message: &T,
) -> Result<(), FileError> {
    stream
        .sender
        .send(&encode(message).map_err(|_| FileError::Protocol)?)
        .await?;
    Ok(())
}
async fn receive_control<T: serde::de::DeserializeOwned>(
    stream: &mut SecureStream,
) -> Result<T, FileError> {
    decode(&stream.receiver.receive().await?).map_err(|_| FileError::Protocol)
}
async fn receive_data(stream: &mut SecureStream) -> Result<bytes::Bytes, FileError> {
    let record = stream.receiver.receive().await?;
    if record.first() == Some(&DATA_TAG) && record.len() > 1 {
        return Ok(record.slice(1..));
    }
    if let Ok(FileReply::Error { message }) = decode(&record) {
        return Err(FileError::Remote(message));
    }
    Err(FileError::Protocol)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn peer_children_preserve_windows_verbatim_and_unix_paths() {
        for (directory, expected) in [
            (r"\\?\C:\owned", r"\\?\C:\owned\file.txt"),
            (r"C:\", r"C:\file.txt"),
            ("/", "/file.txt"),
            ("/owned/", "/owned/file.txt"),
        ] {
            assert_eq!(remote_child(directory, "file.txt").unwrap(), expected);
        }
        assert!(remote_child(r"\\?\C:\owned", "../escape").is_err());
    }
    #[test]
    fn remote_paths_cannot_select_devices_ads_or_parent_directories() {
        for path in [
            r"C:\safe\..\private",
            r"\\server\share\file",
            r"\\.\PhysicalDrive0",
            r"C:\safe\file:secret",
            r"C:\safe\NUL.txt",
            r"C:\safe\COM1",
            r"relative",
        ] {
            assert!(local_path(path).is_err(), "accepted {path}");
        }
        for name in [
            "CON",
            "LPT1.txt",
            "file:stream",
            "../escape",
            "trailing.",
            "trailing ",
        ] {
            assert!(child(r"C:\safe", name).is_err(), "accepted {name}");
        }
        assert!(child(r"C:\safe", "ordinary.txt").is_ok());
    }
}
