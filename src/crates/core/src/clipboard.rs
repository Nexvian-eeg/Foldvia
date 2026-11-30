//! A dedicated bulk-priority stream. Clipboard access is a separate local user
//! action: this runtime never reads or writes an OS clipboard on peer request.
use crate::{bulk::BulkGate, peer::ConnectedPeer};
use foldvia_protocol::clipboard::{self, Record};
use foldvia_transport::records::{SecureReceiver, SecureSender, SecureStream};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use zeroize::{Zeroize, Zeroizing};
const DEADLINE: Duration = Duration::from_secs(30);
pub struct SendText {
    pub text: Zeroizing<String>,
    pub completed: oneshot::Sender<Result<(), String>>,
}
pub struct ReceivedText {
    pub id: u64,
    pub text: Zeroizing<String>,
    pub stored: oneshot::Sender<()>,
}
struct AwaitingReceipt {
    id: u64,
    completed: oneshot::Sender<Result<(), String>>,
    deadline: tokio::time::Instant,
}
fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub async fn run(
    peer: Arc<ConnectedPeer>,
    stream: SecureStream,
    requests: mpsc::Receiver<SendText>,
    received: mpsc::Sender<ReceivedText>,
    gate: Arc<BulkGate>,
) -> Result<(), String> {
    if !peer.permissions().clipboard {
        return Err("会话未获文本剪贴板授权。".into());
    }
    let (acks, ack_rx) = mpsc::channel(1);
    let (stored, stored_rx) = mpsc::channel(1);
    let mut jobs = JoinSet::new();
    jobs.spawn(read(stream.receiver, received, acks, stored));
    jobs.spawn(write(stream.sender, requests, ack_rx, stored_rx, gate));
    let result = tokio::select! {
        _=peer.connection.closed()=>Ok(()),
        result=jobs.join_next()=>result.ok_or("剪贴板通道已结束。")?.map_err(error)?,
    };
    jobs.abort_all();
    // Connection closure and its reader error become ready together. Closing a
    // session is not a successful transfer: outstanding receipts are dropped.
    if peer.connection.close_reason().is_some() {
        Ok(())
    } else {
        result
    }
}
async fn read(
    mut receiver: SecureReceiver,
    received: mpsc::Sender<ReceivedText>,
    acks: mpsc::Sender<u64>,
    stored: mpsc::Sender<u64>,
) -> Result<(), String> {
    let mut last = 0u64;
    let mut active: Option<(u64, usize, Zeroizing<Vec<u8>>)> = None;
    loop {
        let data = receiver.receive().await.map_err(error)?;
        match Record::decode(&data).map_err(error)? {
            Record::Stored(id) => acks.send(id).await.map_err(error)?,
            Record::Start { id, bytes } => {
                if active.is_some() || id != last.checked_add(1).ok_or("文本序号溢出。")? {
                    return Err("文本传输顺序无效。".into());
                }
                active = Some((id, bytes, Zeroizing::new(Vec::with_capacity(bytes))));
            }
            Record::Chunk(chunk) => {
                let (_, size, buffer) = active.as_mut().ok_or("文本数据缺少起始记录。")?;
                if buffer.len() + chunk.len() > *size {
                    return Err("文本数据超出声明长度。".into());
                }
                buffer.extend_from_slice(chunk);
            }
            Record::End => {
                let (id, size, mut bytes) = active.take().ok_or("文本结束记录缺少传输。")?;
                if bytes.len() != size {
                    return Err("文本传输被截断。".into());
                }
                let text = match String::from_utf8(std::mem::take(&mut *bytes)) {
                    Ok(text) => Zeroizing::new(text),
                    Err(e) => {
                        e.into_bytes().zeroize();
                        return Err("文本不是有效的 UTF-8。".into());
                    }
                };
                clipboard::validate(&text).map_err(error)?;
                let (receipt, accepted) = oneshot::channel();
                received
                    .send(ReceivedText {
                        id,
                        text,
                        stored: receipt,
                    })
                    .await
                    .map_err(|_| "应用已停止接收文本。".to_string())?;
                tokio::time::timeout(DEADLINE, accepted)
                    .await
                    .map_err(|_| "应用未及时处理接收文本。")?
                    .map_err(error)?;
                stored.send(id).await.map_err(error)?;
                last = id;
            }
        }
    }
}
async fn acknowledge(sender: &mut SecureSender, id: u64) -> Result<(), String> {
    sender
        .send(&Record::Stored(id).encode().map_err(error)?)
        .await
        .map_err(error)
}
async fn send_text(
    sender: &mut SecureSender,
    id: u64,
    text: &str,
    stored: &mut mpsc::Receiver<u64>,
    gate: &BulkGate,
) -> Result<(), String> {
    clipboard::validate(text).map_err(error)?;
    sender
        .send(
            &Record::Start {
                id,
                bytes: text.len(),
            }
            .encode()
            .map_err(error)?,
        )
        .await
        .map_err(error)?;
    for chunk in text.as_bytes().chunks(clipboard::CHUNK_BYTES) {
        let data = Zeroizing::new(Record::Chunk(chunk).encode().map_err(error)?);
        loop {
            tokio::select! {
                ack=stored.recv()=>acknowledge(sender,ack.ok_or("文本确认通道已关闭。")?).await?,
                budget=gate.acquire(data.len()+20)=>{budget.map_err(error)?;break;}
            }
        }
        sender.send(&data).await.map_err(error)?;
    }
    sender
        .send(&Record::End.encode().map_err(error)?)
        .await
        .map_err(error)
}
async fn write(
    mut sender: SecureSender,
    mut requests: mpsc::Receiver<SendText>,
    mut acks: mpsc::Receiver<u64>,
    mut stored: mpsc::Receiver<u64>,
    gate: Arc<BulkGate>,
) -> Result<(), String> {
    let mut next = 0u64;
    let mut pending: Option<AwaitingReceipt> = None;
    loop {
        let deadline = pending
            .as_ref()
            .map(|p| p.deadline)
            .unwrap_or_else(|| tokio::time::Instant::now() + DEADLINE);
        tokio::select! {
            ack=stored.recv()=>acknowledge(&mut sender,ack.ok_or("文本确认通道已关闭。")?).await?,
            ack=acks.recv()=>{
                let id=ack.ok_or("文本回执通道已关闭。")?;
                let Some(receipt)=pending.take() else {return Err("收到未请求的文本回执。".into());};
                if id!=receipt.id {return Err("文本回执序号无效。".into());}
                let _=receipt.completed.send(Ok(()));
            }
            request=requests.recv(),if pending.is_none()=>{
                let Some(request)=request else {return Err("应用已关闭文本通道。".into());};
                next=next.checked_add(1).ok_or("文本序号溢出。")?;
                let result=tokio::time::timeout(DEADLINE,send_text(&mut sender,next,&request.text,&mut stored,&gate)).await.map_err(|_|"文本发送超时。".to_string()).and_then(|r|r);
                if let Err(e)=result {let _=request.completed.send(Err(e.clone()));return Err(e);}
                pending=Some(AwaitingReceipt {id:next,completed:request.completed,deadline:tokio::time::Instant::now()+DEADLINE});
            }
            _=tokio::time::sleep_until(deadline),if pending.is_some()=>{
                if let Some(receipt)=pending.take() {let _=receipt.completed.send(Err("对端未确认收到文本。".into()));}
                return Err("文本送达回执超时。".into());
            }
        }
    }
}
