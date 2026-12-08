//! Bidirectional QUIC file transfer client for Android (protocol v13+).

use anyhow::{anyhow, bail, ensure, Context, Result};
use my_remote_net::quic_transport::{QuicConnection, RecvStream, SendStream};
use my_remote_proto::file_transfer::{
    Directory, Entry, Reply, Request, Response, CHUNK_BYTES, REPLY_MAX_BYTES, STREAM_SELECTOR,
};
use my_remote_proto::{read_framed_msg_limited, write_framed_msg};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::time::timeout;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const BULK_PRIORITY: i32 = -15;
const MAX_LIST_PAGES: usize = 25;

struct FileStream {
    send: SendStream,
    recv: RecvStream,
    complete: bool,
}

impl FileStream {
    async fn open(conn: &QuicConnection, request: Request) -> Result<Self> {
        timeout(REQUEST_TIMEOUT, async {
            let (send, recv) = conn.open_bi().await?;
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
        let resp: Response = timeout(
            REQUEST_TIMEOUT,
            read_framed_msg_limited(&mut self.recv, REPLY_MAX_BYTES),
        )
        .await
        .context("等待远端文件操作确认超时")??;
        resp.map_err(anyhow::Error::msg)
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(0u32.into());
            let _ = self.recv.stop(0u32.into());
        }
    }
}

pub(crate) async fn list_remote_directory(
    conn: &QuicConnection,
    path: Option<String>,
) -> Result<Directory> {
    let mut after = None;
    let mut combined: Option<Directory> = None;
    for _ in 0..MAX_LIST_PAGES {
        let mut stream = FileStream::open(
            conn,
            Request::List {
                path: path.clone(),
                after: after.clone(),
            },
        )
        .await?;
        stream.send.finish()?;
        let Reply::Directory(mut page) = stream.reply().await? else {
            bail!("远端返回了无效的目录结果");
        };
        stream.complete = true;
        let next = page.next.take();
        match &mut combined {
            Some(dir) => {
                dir.entries.append(&mut page.entries);
                dir.next = next.clone();
            }
            None => {
                page.next = next.clone();
                combined = Some(page);
            }
        }
        if next.is_none() {
            break;
        }
        after = next;
    }
    combined.ok_or_else(|| anyhow!("无法读取远端目录"))
}

pub(crate) async fn create_remote_directory(
    conn: &QuicConnection,
    directory: String,
    name: String,
) -> Result<()> {
    let mut stream = FileStream::open(conn, Request::CreateDirectory { directory, name }).await?;
    stream.send.finish()?;
    match stream.reply().await? {
        Reply::Ready => {
            stream.complete = true;
            Ok(())
        }
        _ => bail!("远端返回了无效的创建目录响应"),
    }
}

pub(crate) async fn download_remote_file<F>(
    conn: &QuicConnection,
    remote_dir: String,
    name: String,
    local_dest: &Path,
    mut on_progress: F,
) -> Result<u64>
where
    F: FnMut(u64, u64),
{
    if let Some(parent) = local_dest.parent() {
        fs::create_dir_all(parent).context("无法创建本地保存目录")?;
    }
    let temp_path = unique_part_path(local_dest);
    let mut out_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .context("无法创建本地临时文件")?;

    let result = async {
        let mut stream = FileStream::open(
            conn,
            Request::Download {
                directory: remote_dir,
                name,
            },
        )
        .await?;
        stream.send.finish()?;
        let Reply::Download { size } = stream.reply().await? else {
            bail!("远端返回了无效的下载响应");
        };

        let mut buf = vec![0u8; CHUNK_BYTES];
        let mut done = 0u64;
        let mut last_cb = Instant::now();
        on_progress(0, size);

        while done < size {
            let chunk = (size - done).min(CHUNK_BYTES as u64) as usize;
            stream
                .recv
                .read_exact(&mut buf[..chunk])
                .await
                .context("远端文件数据中断")?;
            out_file
                .write_all(&buf[..chunk])
                .context("写入手机存储失败")?;
            done += chunk as u64;
            if done == size || last_cb.elapsed() >= Duration::from_millis(80) {
                on_progress(done, size);
                last_cb = Instant::now();
            }
        }
        ensure!(
            stream.recv.read(&mut buf[..1]).await?.is_none(),
            "接收到的文件大小超出声明"
        );
        out_file.flush()?;
        drop(out_file);
        if local_dest.exists() {
            let _ = fs::remove_file(local_dest);
        }
        fs::rename(&temp_path, local_dest).context("保存下载文件失败")?;
        stream.complete = true;
        Ok(size)
    }
    .await;

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

pub(crate) async fn upload_local_file<F>(
    conn: &QuicConnection,
    local_src: &Path,
    remote_dir: String,
    remote_name: String,
    mut on_progress: F,
) -> Result<u64>
where
    F: FnMut(u64, u64),
{
    let mut file = File::open(local_src).context("无法打开待上传文件")?;
    let meta = file.metadata().context("无法读取待上传文件属性")?;
    ensure!(meta.is_file(), "只能上传普通文件");
    let size = meta.len();

    let mut stream = FileStream::open(
        conn,
        Request::Upload {
            directory: remote_dir,
            name: remote_name,
            size,
        },
    )
    .await?;
    ensure!(
        matches!(stream.reply().await?, Reply::Ready),
        "远端电脑未准备好接收文件"
    );
    let _ = stream.send.set_priority(BULK_PRIORITY);

    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut done = 0u64;
    let mut last_cb = Instant::now();
    on_progress(0, size);

    while done < size {
        let chunk = (size - done).min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buf[..chunk])
            .context("读取手机源文件失败")?;
        stream.send.write_all(&buf[..chunk]).await?;
        done += chunk as u64;
        if done == size || last_cb.elapsed() >= Duration::from_millis(80) {
            on_progress(done, size);
            last_cb = Instant::now();
        }
    }
    stream.send.finish()?;
    ensure!(
        matches!(stream.reply().await?, Reply::Saved),
        "远端电脑未确认文件已保存"
    );
    stream.complete = true;
    Ok(size)
}

fn unique_part_path(dest: &Path) -> PathBuf {
    let base = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    dest.with_file_name(format!(".{base}.{nonce}.part"))
}

#[derive(serde::Serialize)]
pub(crate) struct DirectoryJson {
    pub path: String,
    pub parent: Option<String>,
    pub roots: Vec<String>,
    pub entries: Vec<EntryJson>,
}

#[derive(serde::Serialize)]
pub(crate) struct EntryJson {
    pub name: String,
    pub is_file: bool,
    pub size: u64,
    pub modified_ms: Option<u64>,
}

impl From<Directory> for DirectoryJson {
    fn from(dir: Directory) -> Self {
        Self {
            path: dir.path,
            parent: dir.parent,
            roots: dir.roots,
            entries: dir
                .entries
                .into_iter()
                .map(|e: Entry| EntryJson {
                    name: e.key.name,
                    is_file: e.key.is_file,
                    size: e.size,
                    modified_ms: e.modified_ms,
                })
                .collect(),
        }
    }
}
