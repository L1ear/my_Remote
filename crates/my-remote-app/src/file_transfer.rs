mod fs;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs::{FileAccess, IncomingFile};
use my_remote_net::quic_transport::{QuicConnection, RecvStream, SendStream};
use my_remote_proto::file_transfer::{
    Directory, EntryKey, Reply, Request, Response, CHUNK_BYTES, REPLY_MAX_BYTES, REQUEST_MAX_BYTES,
    STREAM_SELECTOR,
};
use my_remote_proto::{read_framed_msg_limited, write_framed_msg};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Semaphore};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const BULK_PRIORITY: i32 = -15;

#[derive(Clone)]
pub(super) struct Server {
    access: FileAccess,
    slots: Arc<Semaphore>,
    stop: CancellationToken,
}

impl Server {
    pub(super) async fn new(stop: CancellationToken) -> Result<Self> {
        let access = tokio::task::spawn_blocking(FileAccess::for_host).await??;
        #[cfg(windows)]
        {
            let (identity, lifetime) = (access.clone(), stop.clone());
            tokio::spawn(async move { identity.watch_logon(lifetime).await });
        }
        Ok(Self {
            access,
            slots: Arc::new(Semaphore::new(2)),
            stop,
        })
    }

    #[cfg(test)]
    pub(super) fn for_test(stop: CancellationToken) -> Self {
        Self {
            access: FileAccess::default(),
            slots: Arc::new(Semaphore::new(2)),
            stop,
        }
    }

    pub(super) async fn serve(&self, mut send: SendStream, mut recv: RecvStream) -> Result<()> {
        let request = timeout(
            FILE_REQUEST_TIMEOUT,
            read_framed_msg_limited(&mut recv, REQUEST_MAX_BYTES),
        )
        .await??;
        if self.stop.is_cancelled() {
            write_reply(&mut send, Err(anyhow!("文件传输会话已结束，请重新连接"))).await?;
            send.finish()?;
            return Ok(());
        }
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            write_reply(&mut send, Err(anyhow!("文件传输忙，请稍后重试"))).await?;
            send.finish()?;
            return Ok(());
        };
        let stop = self.stop.clone();
        self.access
            .clone()
            .run(move |access| async move {
                let _permit = permit;
                let result = tokio::select! {
                    biased;
                    _ = stop.cancelled() => Err(anyhow!("远控会话已结束")),
                    result = serve_request(&access, request, &mut send, &mut recv) => result,
                };
                if result.is_err() {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                }
                result
            })
            .await
    }
}

enum HostOperation {
    Reply(Reply),
    Read(File, u64),
    Write(IncomingFile, u64),
}

async fn serve_request(
    access: &FileAccess,
    request: Request,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    let operation = match request {
        Request::List { path, after } => access
            .list(path.as_deref(), after.as_ref())
            .map(|listing| HostOperation::Reply(Reply::Directory(listing))),
        Request::CreateDirectory { directory, name } => {
            fs::create_directory(&directory, &name).map(|()| HostOperation::Reply(Reply::Ready))
        }
        Request::Download { directory, name } => {
            fs::open_file(&directory, &name).map(|(file, size)| HostOperation::Read(file, size))
        }
        Request::Upload {
            directory,
            name,
            size,
        } => IncomingFile::create(&directory, &name).map(|file| HostOperation::Write(file, size)),
    };
    match operation {
        Err(error) => write_reply(send, Err(error)).await?,
        Ok(HostOperation::Reply(reply)) => write_reply(send, Ok(reply)).await?,
        Ok(HostOperation::Read(mut file, size)) => {
            write_reply(send, Ok(Reply::Download { size })).await?;
            send.set_priority(BULK_PRIORITY)?;
            send_contents(&mut file, size, send, &mut TransferProgress::default()).await?;
        }
        Ok(HostOperation::Write(file, size)) => {
            write_reply(send, Ok(Reply::Ready)).await?;
            let result = receive_contents(file, size, recv, &mut TransferProgress::default()).await;
            write_reply(send, result.map(|()| Reply::Saved)).await?;
        }
    }
    send.finish()?;
    Ok(())
}

async fn write_reply(send: &mut SendStream, response: Result<Reply>) -> Result<()> {
    let response: Response = response.map_err(|error| format!("{error:#}"));
    write_framed_msg(send, &response).await
}

#[derive(Debug, Clone)]
pub(super) struct Client(QuicConnection);

impl Client {
    pub(super) fn new(connection: QuicConnection) -> Self {
        Self(connection)
    }

    pub(super) fn same_session(&self, other: &Self) -> bool {
        self.0.stable_id() == other.0.stable_id()
    }

    pub(super) async fn list(
        &self,
        remote: bool,
        path: Option<String>,
        after: Option<EntryKey>,
    ) -> Result<Directory> {
        if !remote {
            return FileAccess::default()
                .run(move |access| async move { access.list(path.as_deref(), after.as_ref()) })
                .await;
        }
        match self.request(Request::List { path, after }).await? {
            Reply::Directory(listing) => Ok(listing),
            _ => bail!("远端返回了无效的目录结果"),
        }
    }

    pub(super) async fn create_directory(
        &self,
        remote: bool,
        directory: String,
        name: String,
    ) -> Result<()> {
        if !remote {
            return FileAccess::default()
                .run(move |_| async move { fs::create_directory(&directory, &name) })
                .await;
        }
        match self
            .request(Request::CreateDirectory { directory, name })
            .await?
        {
            Reply::Ready => Ok(()),
            _ => bail!("远端返回了无效的目录结果"),
        }
    }

    async fn request(&self, request: Request) -> Result<Reply> {
        let mut stream = RequestStream::open(&self.0, request).await?;
        stream.send.finish()?;
        let reply = stream.reply().await?;
        stream.complete = true;
        Ok(reply)
    }

    pub(super) async fn transfer(
        self,
        upload: bool,
        local: String,
        remote: String,
        name: String,
        cancel: CancellationToken,
        mut progress: TransferProgress,
    ) -> Result<()> {
        FileAccess::default()
            .run(move |_| async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(anyhow!("传输已取消")),
                    result = async {
                        if upload {
                            self.upload(local, remote, name, &mut progress).await
                        } else {
                            self.download(local, remote, name, &mut progress).await
                        }
                    } => result,
                }
            })
            .await
    }

    async fn upload(
        &self,
        local: String,
        remote: String,
        name: String,
        progress: &mut TransferProgress,
    ) -> Result<()> {
        let (mut file, size) = fs::open_file(&local, &name)?;
        let mut stream = RequestStream::open(
            &self.0,
            Request::Upload {
                directory: remote,
                name,
                size,
            },
        )
        .await?;
        ensure!(
            matches!(stream.reply().await?, Reply::Ready),
            "远端未准备好接收"
        );
        stream.send.set_priority(BULK_PRIORITY)?;
        send_contents(&mut file, size, &mut stream.send, progress).await?;
        stream.send.finish()?;
        ensure!(
            matches!(stream.reply().await?, Reply::Saved),
            "远端未确认文件已保存"
        );
        stream.complete = true;
        Ok(())
    }

    async fn download(
        &self,
        local: String,
        remote: String,
        name: String,
        progress: &mut TransferProgress,
    ) -> Result<()> {
        let file = IncomingFile::create(&local, &name)?;
        let mut stream = RequestStream::open(
            &self.0,
            Request::Download {
                directory: remote,
                name,
            },
        )
        .await?;
        stream.send.finish()?;
        let Reply::Download { size } = stream.reply().await? else {
            bail!("远端返回了无效的文件结果");
        };
        receive_contents(file, size, &mut stream.recv, progress).await?;
        stream.complete = true;
        Ok(())
    }
}

struct RequestStream {
    send: SendStream,
    recv: RecvStream,
    complete: bool,
}

impl RequestStream {
    async fn open(connection: &QuicConnection, request: Request) -> Result<Self> {
        timeout(FILE_REQUEST_TIMEOUT, async {
            let (send, recv) = connection.open_bi().await?;
            let mut stream = Self {
                send,
                recv,
                complete: false,
            };
            write_framed_msg(&mut stream.send, &STREAM_SELECTOR).await?;
            write_framed_msg(&mut stream.send, &request).await?;
            Ok(stream)
        })
        .await
        .context("打开文件传输通道超时")?
    }

    async fn reply(&mut self) -> Result<Reply> {
        let response: Response = timeout(
            FILE_REQUEST_TIMEOUT,
            read_framed_msg_limited(&mut self.recv, REPLY_MAX_BYTES),
        )
        .await
        .context("等待远端文件操作确认超时")??;
        response.map_err(anyhow::Error::msg)
    }
}

impl Drop for RequestStream {
    fn drop(&mut self) {
        if !self.complete {
            // Quinn otherwise finishes the send stream on Drop. A failed or
            // canceled upload must send RESET instead of committing on EOF.
            let _ = self.send.reset(0u32.into());
            let _ = self.recv.stop(0u32.into());
        }
    }
}

#[derive(Default)]
pub(super) struct TransferProgress {
    pause: Option<watch::Receiver<bool>>,
    callback: Option<Box<dyn FnMut(u64, u64) + Send>>,
}

impl TransferProgress {
    pub(super) fn new(
        pause: watch::Receiver<bool>,
        callback: impl FnMut(u64, u64) + Send + 'static,
    ) -> Self {
        Self {
            pause: Some(pause),
            callback: Some(Box::new(callback)),
        }
    }

    async fn wait(&mut self) -> Result<()> {
        if let Some(pause) = &mut self.pause {
            while *pause.borrow_and_update() {
                pause.changed().await.context("文件传输窗口已关闭")?;
            }
        }
        Ok(())
    }

    fn update(&mut self, done: u64, size: u64) {
        if let Some(callback) = &mut self.callback {
            callback(done, size);
        }
    }
}

async fn send_contents(
    file: &mut File,
    size: u64,
    send: &mut SendStream,
    progress: &mut TransferProgress,
) -> Result<()> {
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut done = 0;
    progress.update(done, size);
    while done < size {
        progress.wait().await?;
        let chunk = (size - done).min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buffer[..chunk])
            .context("读取源文件失败，文件可能已变更")?;
        send.write_all(&buffer[..chunk]).await?;
        done += chunk as u64;
        progress.update(done, size);
    }
    progress.wait().await?;
    ensure!(
        file.read(&mut buffer[..1])? == 0,
        "传输时源文件大小发生变化"
    );
    Ok(())
}

async fn receive_contents(
    mut file: IncomingFile,
    size: u64,
    recv: &mut RecvStream,
    progress: &mut TransferProgress,
) -> Result<()> {
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut done = 0;
    progress.update(done, size);
    while done < size {
        progress.wait().await?;
        let chunk = (size - done).min(CHUNK_BYTES as u64) as usize;
        recv.read_exact(&mut buffer[..chunk])
            .await
            .context("文件数据未完整接收")?;
        file.file
            .write_all(&buffer[..chunk])
            .context("写入目标文件失败")?;
        done += chunk as u64;
        progress.update(done, size);
    }
    progress.wait().await?;
    ensure!(
        recv.read(&mut buffer[..1]).await?.is_none(),
        "文件数据超过声明的大小"
    );
    file.save()
}
