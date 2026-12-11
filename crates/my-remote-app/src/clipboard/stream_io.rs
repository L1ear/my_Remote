//! 剪贴板大容量异步分块流式收发管线（无损图片 + 多文件/目录树）。
//!
//! Phase 3 核心加固：
//! - 接收端所有磁盘 I/O（目录创建、文件写入、SHA-256 校验、缓存清理与 `StagingManager::drop`）
//!   全部卸载至独立的 `spawn_blocking` 磁盘写工作线程 (`StagingDiskWorker`)，严禁阻塞 Tokio 异步调度线程；
//! - 单次传输的协议/校验/磁盘异常严格隔离在当前 `transfer_id`，不撕裂整条剪贴板长连接流，
//!   后续新复制的图片或文件可立即继续传输。

use super::backend::with_interactive_user_impersonation;
use super::staging::{
    build_outbound_file_plan, format_files_label, sanitize_relative_path, validate_single_filename,
    StagingManager,
};
use super::sync_engine::canonical_rgba_sha256;
use super::{ClipboardSyncHandle, ClipboardTransferProgress, TransferDirection, TransferKind};
use anyhow::{anyhow, bail, ensure, Context, Result};
use my_remote_proto::{
    read_framed_msg_limited_opt, write_framed_msg, ClipboardFileEntry, ClipboardStreamMsg,
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_STREAM_MAX_FRAME_BYTES, MAX_CLIPBOARD_FILES_TOTAL_BYTES,
    MAX_CLIPBOARD_FILE_ENTRIES, MAX_CLIPBOARD_IMAGE_RAW_BYTES,
};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

pub(super) enum OutboundBulkJob {
    Image {
        epoch: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        sha256: [u8; 32],
    },
    Files {
        epoch: u64,
        roots: Vec<PathBuf>,
    },
}

enum FileReadPiece {
    Chunk(Vec<u8>),
    End([u8; 32]),
}

pub(super) async fn run_bulk_sender<W>(
    handle: Arc<ClipboardSyncHandle>,
    mut writer: W,
    mut rx: tokio_mpsc::Receiver<OutboundBulkJob>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut next_transfer_id = 1u64;

    while let Some(mut job) = rx.recv().await {
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if !handle.outbound_enabled.load(Ordering::Relaxed) {
            continue;
        }

        let transfer_id = next_transfer_id;
        next_transfer_id += 1;

        match job {
            OutboundBulkJob::Image {
                epoch,
                width,
                height,
                rgba,
                sha256,
            } => {
                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }
                let raw_rgba_len = rgba.len() as u64;
                let label = format!("{width}×{height}");
                let compressed = match tokio::task::spawn_blocking(move || {
                    zstd::bulk::compress(&rgba, 1)
                })
                .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        tracing::warn!("压缩剪贴板图片失败: {e}");
                        continue;
                    }
                    Err(_) => continue,
                };

                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }

                let total_wire = compressed.len() as u64;
                tracing::info!(
                    "开始发送剪贴板图片 ({}, id={transfer_id}): {label}, raw={} KiB, zstd={} KiB",
                    handle.role,
                    raw_rgba_len / 1024,
                    total_wire / 1024
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Image,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes: total_wire.max(1),
                    completed: false,
                    error: None,
                }));

                write_framed_msg(
                    &mut writer,
                    &ClipboardStreamMsg::ImageStart {
                        transfer_id,
                        width,
                        height,
                        raw_rgba_len,
                        compressed_len: total_wire,
                        content_sha256: sha256,
                    },
                )
                .await?;

                let mut sent = 0u64;
                let mut aborted = false;
                let mut last_ui_tick = Instant::now();
                for ch in compressed.chunks(CLIPBOARD_CHUNK_BYTES) {
                    if handle.outbound_epoch.load(Ordering::Acquire) != epoch
                        || !handle.outbound_enabled.load(Ordering::Relaxed)
                    {
                        write_framed_msg(&mut writer, &ClipboardStreamMsg::Abort { transfer_id })
                            .await?;
                        aborted = true;
                        break;
                    }
                    write_framed_msg(
                        &mut writer,
                        &ClipboardStreamMsg::ImageChunk {
                            transfer_id,
                            data: ch.to_vec(),
                        },
                    )
                    .await?;
                    sent += ch.len() as u64;
                    if last_ui_tick.elapsed() >= Duration::from_millis(50) {
                        last_ui_tick = Instant::now();
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Upload,
                            kind: TransferKind::Image,
                            label: label.clone(),
                            transferred_bytes: sent,
                            total_bytes: total_wire.max(1),
                            completed: false,
                            error: None,
                        }));
                    }
                }

                if aborted {
                    handle.emit_progress(None);
                    continue;
                }

                write_framed_msg(&mut writer, &ClipboardStreamMsg::ImageFinish { transfer_id })
                    .await?;
                tracing::info!(
                    "剪贴板图片发送完成 ({}, id={transfer_id}): {label}",
                    handle.role
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Image,
                    label,
                    transferred_bytes: total_wire.max(1),
                    total_bytes: total_wire.max(1),
                    completed: true,
                    error: None,
                }));
            }
            OutboundBulkJob::Files { epoch, roots } => {
                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }
                let plan = match tokio::task::spawn_blocking(move || {
                    with_interactive_user_impersonation(|| build_outbound_file_plan(&roots))
                })
                .await
                {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        let msg = format!("{e}");
                        tracing::warn!("准备剪贴板文件传输失败: {msg}");
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Upload,
                            kind: TransferKind::Files,
                            label: "文件剪贴板".to_string(),
                            transferred_bytes: 0,
                            total_bytes: 1,
                            completed: false,
                            error: Some(msg),
                        }));
                        continue;
                    }
                    Err(_) => continue,
                };

                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }

                let label = format_files_label(&plan.top_names);
                let total_bytes = plan.total_bytes.max(1);
                tracing::info!(
                    "开始发送剪贴板文件 ({}, id={transfer_id}): {label} ({} 项, {} bytes)",
                    handle.role,
                    plan.entries.len(),
                    plan.total_bytes
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Files,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes,
                    completed: false,
                    error: None,
                }));

                write_framed_msg(
                    &mut writer,
                    &ClipboardStreamMsg::FilesStart {
                        transfer_id,
                        total_bytes: plan.total_bytes,
                        top_names: plan.top_names.clone(),
                        entries: plan.entries.clone(),
                    },
                )
                .await?;

                let mut sent_total = 0u64;
                let mut aborted = false;
                let mut last_ui_tick = Instant::now();

                for (idx, (entry, src_opt)) in
                    plan.entries.iter().zip(plan.source_files.iter()).enumerate()
                {
                    if entry.is_dir {
                        continue;
                    }
                    let Some(src_path) = src_opt.clone() else {
                        continue;
                    };
                    let entry_index = idx as u32;

                    let (chunk_tx, mut chunk_rx) =
                        tokio_mpsc::channel::<Result<FileReadPiece>>(4);
                    let epoch_ref = handle.outbound_epoch.clone();
                    let out_flag = handle.outbound_enabled.clone();
                    let expected_size = entry.size;
                    let reader_job = tokio::task::spawn_blocking(move || {
                        with_interactive_user_impersonation(|| {
                            let mut f = File::open(&src_path).with_context(|| {
                                format!("打开文件 {} 失败", src_path.display())
                            })?;
                            let mut buf = vec![0u8; CLIPBOARD_CHUNK_BYTES];
                            let mut hasher = Sha256::new();
                            let mut read_sum = 0u64;
                            loop {
                                if epoch_ref.load(Ordering::Acquire) != epoch
                                    || !out_flag.load(Ordering::Relaxed)
                                {
                                    return Ok(true);
                                }
                                let n = f.read(&mut buf)?;
                                if n == 0 {
                                    break;
                                }
                                read_sum += n as u64;
                                ensure!(
                                    read_sum <= expected_size,
                                    "文件在复制传输期间被修改变长"
                                );
                                hasher.update(&buf[..n]);
                                if chunk_tx
                                    .blocking_send(Ok(FileReadPiece::Chunk(buf[..n].to_vec())))
                                    .is_err()
                                {
                                    return Ok(true);
                                }
                            }
                            ensure!(
                                read_sum == expected_size,
                                "文件在复制传输期间被截断 ({read_sum} != {expected_size})"
                            );
                            let digest: [u8; 32] = hasher.finalize().into();
                            let _ = chunk_tx.blocking_send(Ok(FileReadPiece::End(digest)));
                            Ok::<bool, anyhow::Error>(false)
                        })
                    });

                    while let Some(piece_res) = chunk_rx.recv().await {
                        if handle.outbound_epoch.load(Ordering::Acquire) != epoch
                            || !handle.outbound_enabled.load(Ordering::Relaxed)
                        {
                            aborted = true;
                            break;
                        }
                        match piece_res {
                            Ok(FileReadPiece::Chunk(data)) => {
                                let dlen = data.len() as u64;
                                write_framed_msg(
                                    &mut writer,
                                    &ClipboardStreamMsg::FileChunk {
                                        transfer_id,
                                        entry_index,
                                        data,
                                    },
                                )
                                .await?;
                                sent_total += dlen;
                                if last_ui_tick.elapsed() >= Duration::from_millis(50) {
                                    last_ui_tick = Instant::now();
                                    handle.emit_progress(Some(ClipboardTransferProgress {
                                        transfer_id,
                                        direction: TransferDirection::Upload,
                                        kind: TransferKind::Files,
                                        label: label.clone(),
                                        transferred_bytes: sent_total.min(total_bytes),
                                        total_bytes,
                                        completed: false,
                                        error: None,
                                    }));
                                }
                            }
                            Ok(FileReadPiece::End(sha256)) => {
                                write_framed_msg(
                                    &mut writer,
                                    &ClipboardStreamMsg::FileEntryEnd {
                                        transfer_id,
                                        entry_index,
                                        sha256,
                                    },
                                )
                                .await?;
                            }
                            Err(e) => {
                                tracing::warn!("读取剪贴板文件失败，中止本次传输: {e:#}");
                                aborted = true;
                                break;
                            }
                        }
                    }

                    match reader_job.await {
                        Ok(Ok(cancelled)) if cancelled => aborted = true,
                        Ok(Err(e)) => {
                            tracing::warn!("剪贴板文件读取异常: {e:#}");
                            aborted = true;
                        }
                        Err(_) => aborted = true,
                        _ => {}
                    }

                    if aborted {
                        write_framed_msg(&mut writer, &ClipboardStreamMsg::Abort { transfer_id })
                            .await?;
                        break;
                    }
                }

                if aborted {
                    handle.emit_progress(None);
                    continue;
                }

                write_framed_msg(&mut writer, &ClipboardStreamMsg::FilesFinish { transfer_id })
                    .await?;
                tracing::info!(
                    "剪贴板文件发送完成 ({}, id={transfer_id}): {label} ({} bytes)",
                    handle.role,
                    plan.total_bytes
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Files,
                    label,
                    transferred_bytes: total_bytes,
                    total_bytes,
                    completed: true,
                    error: None,
                }));
            }
        }
    }
    Ok(())
}

// ───────────────────── 接收端阻塞磁盘工作线程（零异步线程磁盘 I/O） ─────────────────────

enum DiskCmd {
    BeginFiles {
        transfer_id: u64,
        total_bytes: u64,
        top_names: Vec<String>,
        entries: Vec<ClipboardFileEntry>,
        reply: oneshot::Sender<Result<String>>,
    },
    WriteChunk {
        transfer_id: u64,
        entry_index: u32,
        data: Vec<u8>,
    },
    FinishEntry {
        transfer_id: u64,
        entry_index: u32,
        sha256: [u8; 32],
        reply: oneshot::Sender<Result<()>>,
    },
    FinishFiles {
        transfer_id: u64,
        reply: oneshot::Sender<Result<(Vec<PathBuf>, u64, String)>>,
    },
    Abort {
        transfer_id: Option<u64>,
    },
}

struct ActiveDiskFiles {
    transfer_id: u64,
    staging_dir: PathBuf,
    total_bytes: u64,
    top_names: Vec<String>,
    entries: Vec<ClipboardFileEntry>,
    resolved_paths: Vec<PathBuf>,
    completed_flags: Vec<bool>,
    open_file: Option<(u32, File, Sha256, u64)>,
    label: String,
    failed: Option<String>,
}

fn spawn_staging_disk_worker(
    staging_root: PathBuf,
    role: &'static str,
) -> (tokio_mpsc::Sender<DiskCmd>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = tokio_mpsc::channel::<DiskCmd>(16);
    let join = tokio::task::spawn_blocking(move || {
        let mut staging = StagingManager::new(&staging_root, role);
        let mut active: Option<ActiveDiskFiles> = None;

        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                DiskCmd::BeginFiles {
                    transfer_id,
                    total_bytes,
                    top_names,
                    entries,
                    reply,
                } => {
                    active = None;
                    staging.abort_incomplete();

                    let res = (|| -> Result<ActiveDiskFiles> {
                        ensure!(
                            !entries.is_empty()
                                && entries.len() <= MAX_CLIPBOARD_FILE_ENTRIES
                                && !top_names.is_empty()
                                && top_names.len() <= MAX_CLIPBOARD_FILE_ENTRIES
                                && total_bytes <= MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                            "文件剪贴板清单为空或超过上限"
                        );
                        for tn in &top_names {
                            validate_single_filename(tn)?;
                        }
                        let staging_dir = staging.begin_transfer(transfer_id)?;
                        let mut resolved_paths = Vec::with_capacity(entries.len());
                        let mut completed_flags = Vec::with_capacity(entries.len());
                        let mut sum_bytes = 0u64;
                        for ent in &entries {
                            let clean_rel = sanitize_relative_path(&ent.rel_path)?;
                            let full_path = staging_dir.join(&clean_rel);
                            if ent.is_dir {
                                fs::create_dir_all(&full_path)?;
                                completed_flags.push(true);
                            } else {
                                if let Some(parent) = full_path.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                sum_bytes = sum_bytes.saturating_add(ent.size);
                                completed_flags.push(false);
                            }
                            resolved_paths.push(full_path);
                        }
                        ensure!(sum_bytes == total_bytes, "文件清单总字节数不一致");
                        let label = format_files_label(&top_names);
                        Ok(ActiveDiskFiles {
                            transfer_id,
                            staging_dir,
                            total_bytes,
                            top_names,
                            entries,
                            resolved_paths,
                            completed_flags,
                            open_file: None,
                            label,
                            failed: None,
                        })
                    })();

                    match res {
                        Ok(state) => {
                            let label = state.label.clone();
                            active = Some(state);
                            let _ = reply.send(Ok(label));
                        }
                        Err(e) => {
                            staging.abort_incomplete();
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                DiskCmd::WriteChunk {
                    transfer_id,
                    entry_index,
                    data,
                } => {
                    let Some(st) = active.as_mut() else {
                        continue;
                    };
                    if st.transfer_id != transfer_id || st.failed.is_some() {
                        continue;
                    }
                    let idx = entry_index as usize;
                    if idx >= st.entries.len() || st.entries[idx].is_dir || st.completed_flags[idx]
                    {
                        st.open_file = None;
                        st.failed = Some("收到非法文件分片索引".to_string());
                        staging.abort_incomplete();
                        continue;
                    }
                    let need_open = st
                        .open_file
                        .as_ref()
                        .map(|(open_idx, _, _, _)| *open_idx != entry_index)
                        .unwrap_or(true);
                    if need_open {
                        if st.open_file.is_some() {
                            st.open_file = None;
                            st.failed = Some("文件分片乱序到达".to_string());
                            staging.abort_incomplete();
                            continue;
                        }
                        match File::create(&st.resolved_paths[idx]) {
                            Ok(f) => {
                                st.open_file = Some((entry_index, f, Sha256::new(), 0));
                            }
                            Err(e) => {
                                st.failed = Some(format!("创建接收缓存文件失败: {e}"));
                                staging.abort_incomplete();
                                continue;
                            }
                        }
                    }
                    if let Some((_, file, hasher, written)) = st.open_file.as_mut() {
                        let next_written = written.saturating_add(data.len() as u64);
                        if next_written > st.entries[idx].size {
                            st.open_file = None;
                            st.failed = Some("文件分片超出声明大小".to_string());
                            staging.abort_incomplete();
                            continue;
                        }
                        if let Err(e) = file.write_all(&data) {
                            st.open_file = None;
                            st.failed = Some(format!("写入缓存文件失败: {e}"));
                            staging.abort_incomplete();
                            continue;
                        }
                        hasher.update(&data);
                        *written = next_written;
                    }
                }
                DiskCmd::FinishEntry {
                    transfer_id,
                    entry_index,
                    sha256,
                    reply,
                } => {
                    let res = (|| -> Result<()> {
                        let st = active
                            .as_mut()
                            .ok_or_else(|| anyhow!("当前没有进行中的文件接收传输"))?;
                        ensure!(st.transfer_id == transfer_id, "transfer_id 不匹配");
                        if let Some(err) = st.failed.clone() {
                            bail!("{err}");
                        }
                        let idx = entry_index as usize;
                        ensure!(
                            idx < st.entries.len() && !st.entries[idx].is_dir,
                            "非法文件条目索引 #{entry_index}"
                        );
                        let finalized = match st.open_file.take() {
                            Some((open_idx, mut f, hasher, written)) if open_idx == entry_index => {
                                f.flush()?;
                                let actual: [u8; 32] = hasher.finalize().into();
                                written == st.entries[idx].size && actual == sha256
                            }
                            None if st.entries[idx].size == 0 => {
                                File::create(&st.resolved_paths[idx])?;
                                let empty_sha: [u8; 32] = Sha256::digest([]).into();
                                empty_sha == sha256
                            }
                            _ => false,
                        };
                        ensure!(finalized, "剪贴板文件 #{entry_index} 大小或 SHA-256 校验失败");
                        st.completed_flags[idx] = true;
                        Ok(())
                    })();
                    if res.is_err() {
                        active = None;
                        staging.abort_incomplete();
                    }
                    let _ = reply.send(res);
                }
                DiskCmd::FinishFiles { transfer_id, reply } => {
                    let taken = active.take();
                    let res = (|| -> Result<(Vec<PathBuf>, u64, String)> {
                        let st = taken.ok_or_else(|| anyhow!("缺少进行中的文件接收传输"))?;
                        ensure!(st.transfer_id == transfer_id, "transfer_id 不匹配");
                        if let Some(err) = st.failed {
                            bail!("{err}");
                        }
                        ensure!(
                            st.open_file.is_none() && st.completed_flags.iter().all(|&ok| ok),
                            "存在未完成的文件条目"
                        );
                        let mut top_paths = Vec::with_capacity(st.top_names.len());
                        for name in &st.top_names {
                            let p = st.staging_dir.join(name);
                            if p.exists() {
                                top_paths.push(p);
                            }
                        }
                        ensure!(!top_paths.is_empty(), "暂存目录中未找到有效顶层项目");
                        staging.mark_completed(st.staging_dir, st.total_bytes);
                        Ok((top_paths, st.total_bytes, st.label))
                    })();
                    if res.is_err() {
                        staging.abort_incomplete();
                    }
                    let _ = reply.send(res);
                }
                DiskCmd::Abort { transfer_id } => {
                    let matches = match (transfer_id, active.as_ref()) {
                        (None, _) => true,
                        (Some(id), Some(st)) => st.transfer_id == id,
                        (Some(_), None) => false,
                    };
                    if matches {
                        active = None;
                        staging.abort_incomplete();
                    }
                }
            }
        }
        // 退出时先释放打开的文件句柄，再触发 StagingManager::drop 清理
        drop(active);
        drop(staging);
    });
    (tx, join)
}

struct InboundImageState {
    transfer_id: u64,
    width: u32,
    height: u32,
    raw_rgba_len: usize,
    compressed_len: usize,
    content_sha256: [u8; 32],
    compressed_buf: Vec<u8>,
    label: String,
    last_ui_tick: Instant,
}

struct InboundFilesTrack {
    transfer_id: u64,
    total_bytes: u64,
    received_bytes: u64,
    label: String,
    last_ui_tick: Instant,
}

enum InboundState {
    None,
    Image(InboundImageState),
    Files(InboundFilesTrack),
}

pub(super) async fn run_bulk_receiver<R>(handle: Arc<ClipboardSyncHandle>, mut reader: R) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (disk_tx, disk_worker) = spawn_staging_disk_worker(handle.staging_root.clone(), handle.role);
    let mut state = InboundState::None;

    let loop_res = loop {
        let msg = match read_framed_msg_limited_opt::<_, ClipboardStreamMsg>(
            &mut reader,
            CLIPBOARD_STREAM_MAX_FRAME_BYTES,
        )
        .await
        {
            Ok(Some(m)) => m,
            Ok(None) => {
                let _ = disk_tx.send(DiskCmd::Abort { transfer_id: None }).await;
                break Ok(());
            }
            Err(e) => {
                let _ = disk_tx.send(DiskCmd::Abort { transfer_id: None }).await;
                handle.emit_progress(None);
                break Err(e.context("读取剪贴板大文件流消息失败"));
            }
        };

        match msg {
            ClipboardStreamMsg::ImageStart {
                transfer_id,
                width,
                height,
                raw_rgba_len,
                compressed_len,
                content_sha256,
            } => {
                if matches!(state, InboundState::Files(_)) {
                    let _ = disk_tx.send(DiskCmd::Abort { transfer_id: None }).await;
                }
                state = InboundState::None;

                let expected_raw = (width as u64)
                    .checked_mul(height as u64)
                    .and_then(|px| px.checked_mul(4))
                    .unwrap_or(0);
                if width == 0
                    || height == 0
                    || expected_raw != raw_rgba_len
                    || raw_rgba_len > MAX_CLIPBOARD_IMAGE_RAW_BYTES
                    || compressed_len > MAX_CLIPBOARD_IMAGE_RAW_BYTES + 1024 * 1024
                {
                    tracing::warn!(
                        "拒绝非法剪贴板图片头: {width}x{height} raw={raw_rgba_len} comp={compressed_len}"
                    );
                    continue;
                }

                let label = format!("{width}×{height}");
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Download,
                    kind: TransferKind::Image,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes: compressed_len.max(1),
                    completed: false,
                    error: None,
                }));

                state = InboundState::Image(InboundImageState {
                    transfer_id,
                    width,
                    height,
                    raw_rgba_len: raw_rgba_len as usize,
                    compressed_len: compressed_len as usize,
                    content_sha256,
                    compressed_buf: Vec::with_capacity(
                        (compressed_len as usize).min(16 * 1024 * 1024),
                    ),
                    label,
                    last_ui_tick: Instant::now(),
                });
            }
            ClipboardStreamMsg::ImageChunk { transfer_id, data } => {
                let InboundState::Image(st) = &mut state else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    continue;
                }
                if st.compressed_buf.len().saturating_add(data.len()) > st.compressed_len {
                    tracing::warn!("剪贴板图片压缩分片超出声明长度，丢弃本次传输");
                    state = InboundState::None;
                    handle.emit_progress(None);
                    continue;
                }
                st.compressed_buf.extend_from_slice(&data);
                if st.last_ui_tick.elapsed() >= Duration::from_millis(50) {
                    st.last_ui_tick = Instant::now();
                    handle.emit_progress(Some(ClipboardTransferProgress {
                        transfer_id,
                        direction: TransferDirection::Download,
                        kind: TransferKind::Image,
                        label: st.label.clone(),
                        transferred_bytes: st.compressed_buf.len() as u64,
                        total_bytes: (st.compressed_len as u64).max(1),
                        completed: false,
                        error: None,
                    }));
                }
            }
            ClipboardStreamMsg::ImageFinish { transfer_id } => {
                let prev = std::mem::replace(&mut state, InboundState::None);
                let InboundState::Image(st) = prev else {
                    continue;
                };
                if st.transfer_id != transfer_id || st.compressed_buf.len() != st.compressed_len {
                    handle.emit_progress(None);
                    continue;
                }
                let raw_len = st.raw_rgba_len;
                let width = st.width;
                let height = st.height;
                let expected_sha = st.content_sha256;
                let compressed_buf = st.compressed_buf;

                let decoded = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let rgba = zstd::bulk::decompress(&compressed_buf, raw_len)
                        .context("解压剪贴板图片失败")?;
                    ensure!(rgba.len() == raw_len, "剪贴板图片解压尺寸不匹配");
                    let actual = canonical_rgba_sha256(width, height, &rgba);
                    ensure!(actual == expected_sha, "剪贴板图片 SHA-256 校验不通过");
                    Ok(rgba)
                })
                .await;

                match decoded {
                    Ok(Ok(rgba)) => {
                        tracing::info!(
                            "已接收远端剪贴板图片 ({}, id={transfer_id}): {width}×{height}, zstd={} KiB",
                            handle.role,
                            st.compressed_len / 1024
                        );
                        handle.apply_remote_image(width, height, rgba, expected_sha);
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Download,
                            kind: TransferKind::Image,
                            label: st.label,
                            transferred_bytes: (st.compressed_len as u64).max(1),
                            total_bytes: (st.compressed_len as u64).max(1),
                            completed: true,
                            error: None,
                        }));
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("校验远端剪贴板图片失败: {e:#}");
                        handle.emit_progress(None);
                    }
                    Err(_) => handle.emit_progress(None),
                }
            }
            ClipboardStreamMsg::FilesStart {
                transfer_id,
                total_bytes,
                top_names,
                entries,
            } => {
                state = InboundState::None;
                let (reply_tx, reply_rx) = oneshot::channel();
                if disk_tx
                    .send(DiskCmd::BeginFiles {
                        transfer_id,
                        total_bytes,
                        top_names,
                        entries,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    break Err(anyhow!("剪贴板磁盘写线程异常中止"));
                }
                match reply_rx.await {
                    Ok(Ok(label)) => {
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Download,
                            kind: TransferKind::Files,
                            label: label.clone(),
                            transferred_bytes: 0,
                            total_bytes: total_bytes.max(1),
                            completed: false,
                            error: None,
                        }));
                        state = InboundState::Files(InboundFilesTrack {
                            transfer_id,
                            total_bytes,
                            received_bytes: 0,
                            label,
                            last_ui_tick: Instant::now(),
                        });
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("拒绝非法剪贴板文件清单 (id={transfer_id}): {e:#}");
                        handle.emit_progress(None);
                    }
                    Err(_) => break Err(anyhow!("剪贴板磁盘写线程异常退出")),
                }
            }
            ClipboardStreamMsg::FileChunk {
                transfer_id,
                entry_index,
                data,
            } => {
                let InboundState::Files(st) = &mut state else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    continue;
                }
                let dlen = data.len() as u64;
                if disk_tx
                    .send(DiskCmd::WriteChunk {
                        transfer_id,
                        entry_index,
                        data,
                    })
                    .await
                    .is_err()
                {
                    break Err(anyhow!("剪贴板磁盘写线程异常中止"));
                }
                st.received_bytes = st.received_bytes.saturating_add(dlen);
                if st.last_ui_tick.elapsed() >= Duration::from_millis(50) {
                    st.last_ui_tick = Instant::now();
                    let denom = st.total_bytes.max(1);
                    handle.emit_progress(Some(ClipboardTransferProgress {
                        transfer_id,
                        direction: TransferDirection::Download,
                        kind: TransferKind::Files,
                        label: st.label.clone(),
                        transferred_bytes: st.received_bytes.min(denom),
                        total_bytes: denom,
                        completed: false,
                        error: None,
                    }));
                }
            }
            ClipboardStreamMsg::FileEntryEnd {
                transfer_id,
                entry_index,
                sha256,
            } => {
                let matches = matches!(&state, InboundState::Files(st) if st.transfer_id == transfer_id);
                if !matches {
                    continue;
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                if disk_tx
                    .send(DiskCmd::FinishEntry {
                        transfer_id,
                        entry_index,
                        sha256,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    break Err(anyhow!("剪贴板磁盘写线程异常中止"));
                }
                match reply_rx.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::warn!("剪贴板文件校验失败，已隔离清理 (id={transfer_id}): {e:#}");
                        state = InboundState::None;
                        handle.emit_progress(None);
                    }
                    Err(_) => break Err(anyhow!("剪贴板磁盘写线程异常退出")),
                }
            }
            ClipboardStreamMsg::FilesFinish { transfer_id } => {
                let prev = std::mem::replace(&mut state, InboundState::None);
                let InboundState::Files(st) = prev else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    let _ = disk_tx
                        .send(DiskCmd::Abort {
                            transfer_id: Some(st.transfer_id),
                        })
                        .await;
                    handle.emit_progress(None);
                    continue;
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                if disk_tx
                    .send(DiskCmd::FinishFiles {
                        transfer_id,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    break Err(anyhow!("剪贴板磁盘写线程异常中止"));
                }
                match reply_rx.await {
                    Ok(Ok((top_paths, total_bytes, label))) => {
                        tracing::info!(
                            "已接收远端剪贴板文件 ({}, id={transfer_id}): {} ({} 项, {} bytes)",
                            handle.role,
                            label,
                            top_paths.len(),
                            total_bytes
                        );
                        handle.apply_remote_files(top_paths);
                        let denom = total_bytes.max(1);
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Download,
                            kind: TransferKind::Files,
                            label,
                            transferred_bytes: denom,
                            total_bytes: denom,
                            completed: true,
                            error: None,
                        }));
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("完成剪贴板文件接收失败 (id={transfer_id}): {e:#}");
                        handle.emit_progress(None);
                    }
                    Err(_) => break Err(anyhow!("剪贴板磁盘写线程异常退出")),
                }
            }
            ClipboardStreamMsg::Abort { transfer_id } => {
                let matches_cur = match &state {
                    InboundState::Image(st) => st.transfer_id == transfer_id,
                    InboundState::Files(st) => st.transfer_id == transfer_id,
                    InboundState::None => false,
                };
                if matches_cur {
                    state = InboundState::None;
                    let _ = disk_tx
                        .send(DiskCmd::Abort {
                            transfer_id: Some(transfer_id),
                        })
                        .await;
                    handle.emit_progress(None);
                }
            }
        }
    };

    drop(disk_tx);
    let _ = disk_worker.await;
    loop_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::backend::WakeNotifier;
    use crate::clipboard::staging::is_staged_by_lucidesk;
    use crate::clipboard::ClipSignal;
    use my_remote_proto::{read_framed_msg_limited, BiStreamHeader, ControlMsg};
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::{mpsc as std_mpsc, Mutex};

    fn test_handle(
        role: &'static str,
        staging_root: PathBuf,
        signal_tx: Option<std_mpsc::Sender<ClipSignal>>,
        bulk_rx: Option<tokio_mpsc::Receiver<OutboundBulkJob>>,
        progress_cb: Option<super::super::ClipboardProgressCallback>,
    ) -> Arc<ClipboardSyncHandle> {
        Arc::new(ClipboardSyncHandle {
            role,
            staging_root,
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(1)),
            signal_tx: Mutex::new(signal_tx),
            wake: WakeNotifier::new(),
            bulk_rx: Mutex::new(bulk_rx),
            progress_cb,
            join: Mutex::new(None),
        })
    }

    #[tokio::test]
    async fn bulk_receiver_reports_error_on_truncated_or_corrupt_stream_and_ok_on_clean_eof() {
        use tokio::io::AsyncWriteExt;

        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_err_{:08x}",
            rand::random::<u32>()
        ));
        fs::create_dir_all(&test_base).unwrap();

        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            write_framed_msg(&mut tx, &ClipboardStreamMsg::Abort { transfer_id: 0 })
                .await
                .unwrap();
            drop(tx);
            let res = run_bulk_receiver(
                test_handle("err-test", test_base.clone(), None, None, None),
                rx,
            )
            .await;
            assert!(res.is_ok(), "clean EOF must return Ok(()), got {res:?}");
        }

        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            tx.write_all(&[0x00, 0x00]).await.unwrap();
            drop(tx);
            let res = run_bulk_receiver(
                test_handle("err-test", test_base.clone(), None, None, None),
                rx,
            )
            .await;
            assert!(res.is_err(), "truncated header must return Err");
        }

        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            tx.write_all(&4u32.to_be_bytes()).await.unwrap();
            tx.write_all(&[0xFF, 0xFF, 0xFF, 0xFF]).await.unwrap();
            drop(tx);
            let res = run_bulk_receiver(
                test_handle("err-test", test_base.clone(), None, None, None),
                rx,
            )
            .await;
            assert!(res.is_err(), "corrupt payload must return Err");
        }

        let _ = fs::remove_dir_all(&test_base);
    }

    #[tokio::test]
    async fn bulk_receiver_isolates_corrupt_transfer_and_accepts_subsequent_valid_transfer() {
        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_iso_{:08x}",
            rand::random::<u32>()
        ));
        let recv_root = test_base.join("staging");
        fs::create_dir_all(&recv_root).unwrap();

        let (sig_tx, sig_rx) = std_mpsc::channel::<ClipSignal>();
        let handle = test_handle("iso-rx", recv_root.clone(), Some(sig_tx), None, None);

        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let rx_task = tokio::spawn(run_bulk_receiver(handle, rx));

        // 1. 故意发送非法路径穿越清单 (id=1)，应被隔离拒绝且不关闭流
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FilesStart {
                transfer_id: 1,
                total_bytes: 3,
                top_names: vec!["../escape.txt".to_string()],
                entries: vec![ClipboardFileEntry {
                    rel_path: "../escape.txt".to_string(),
                    is_dir: false,
                    size: 3,
                }],
            },
        )
        .await
        .unwrap();

        // 2. 紧接着在同一条流上发送 SHA-256 错误的文件 (id=2)，应被隔离清理且不关闭流
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FilesStart {
                transfer_id: 2,
                total_bytes: 5,
                top_names: vec!["bad.txt".to_string()],
                entries: vec![ClipboardFileEntry {
                    rel_path: "bad.txt".to_string(),
                    is_dir: false,
                    size: 5,
                }],
            },
        )
        .await
        .unwrap();
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FileChunk {
                transfer_id: 2,
                entry_index: 0,
                data: b"hello".to_vec(),
            },
        )
        .await
        .unwrap();
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FileEntryEnd {
                transfer_id: 2,
                entry_index: 0,
                sha256: [0xFFu8; 32], // wrong hash
            },
        )
        .await
        .unwrap();
        write_framed_msg(&mut tx, &ClipboardStreamMsg::FilesFinish { transfer_id: 2 })
            .await
            .unwrap();

        // 3. 紧接着发送合法文件 (id=3) -> 必须完好落盘并交付系统剪贴板
        let good_payload = b"isolated-recovery-ok";
        let good_sha: [u8; 32] = Sha256::digest(good_payload).into();
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FilesStart {
                transfer_id: 3,
                total_bytes: good_payload.len() as u64,
                top_names: vec!["good.txt".to_string()],
                entries: vec![ClipboardFileEntry {
                    rel_path: "good.txt".to_string(),
                    is_dir: false,
                    size: good_payload.len() as u64,
                }],
            },
        )
        .await
        .unwrap();
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FileChunk {
                transfer_id: 3,
                entry_index: 0,
                data: good_payload.to_vec(),
            },
        )
        .await
        .unwrap();
        write_framed_msg(
            &mut tx,
            &ClipboardStreamMsg::FileEntryEnd {
                transfer_id: 3,
                entry_index: 0,
                sha256: good_sha,
            },
        )
        .await
        .unwrap();
        write_framed_msg(&mut tx, &ClipboardStreamMsg::FilesFinish { transfer_id: 3 })
            .await
            .unwrap();
        drop(tx);

        rx_task.await.unwrap().unwrap();
        let sig = sig_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match sig {
            ClipSignal::RemoteFiles { top_paths } => {
                assert_eq!(top_paths.len(), 1);
                assert_eq!(fs::read(&top_paths[0]).unwrap(), good_payload);
            }
            _ => panic!("expected RemoteFiles for id=3"),
        }
        let _ = fs::remove_dir_all(&test_base);
    }

    #[tokio::test]
    async fn quic_v16_bi_stream_header_routes_host_to_viewer_file_copy_without_deadlock() {
        use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
        use tokio::time::timeout;

        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_quic_{:08x}",
            rand::random::<u32>()
        ));
        let src_dir = test_base.join("win_src");
        let recv_root = test_base.join("mac_staging");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&recv_root).unwrap();

        let src_file = src_dir.join("测试 报告.pdf");
        let payload: Vec<u8> = (0..300 * 1024).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        fs::write(&src_file, &payload).unwrap();

        let server = QuicHostServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint()).unwrap();

        let (host_bulk_tx, host_bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let host_handle = test_handle(
            "host-test",
            test_base.join("host_staging"),
            None,
            Some(host_bulk_rx),
            None,
        );

        let (viewer_sig_tx, viewer_sig_rx) = std_mpsc::channel::<ClipSignal>();
        let (_viewer_bulk_tx, viewer_bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let viewer_handle = test_handle(
            "viewer-test",
            recv_root.clone(),
            Some(viewer_sig_tx),
            Some(viewer_bulk_rx),
            None,
        );

        let host_handle_bg = host_handle.clone();
        let host_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (_ctrl_tx, mut ctrl_rx) = conn.accept_bi().await.unwrap();
            let hello: u32 = read_framed_msg_limited(&mut ctrl_rx, 16).await.unwrap();
            assert_eq!(hello, 1);

            // v16: 主控端发送 BiStreamHeader::ClipboardBulk 立刻唤醒 accept_bi()
            let (clip_tx, mut clip_rx) = timeout(Duration::from_secs(3), conn.accept_bi())
                .await
                .expect("host accept_bi() must wake up immediately after BiStreamHeader")
                .unwrap();
            let hdr: BiStreamHeader = read_framed_msg_limited(&mut clip_rx, 64).await.unwrap();
            assert_eq!(hdr, BiStreamHeader::ClipboardBulk);

            let clip_fut = host_handle_bg.drive_bulk_io(clip_tx, clip_rx);
            let extra_fut = async {
                let (mut s_tx, mut s_rx) = conn.accept_bi().await.unwrap();
                let extra_hdr: BiStreamHeader =
                    read_framed_msg_limited(&mut s_rx, 64).await.unwrap();
                assert_eq!(extra_hdr, BiStreamHeader::SecondaryDisplay { display_id: 2 });
                write_framed_msg(&mut s_tx, &99u32).await.unwrap();
            };

            let _ = tokio::join!(extra_fut, async {
                let _ = timeout(Duration::from_secs(5), clip_fut).await;
            });
        });

        let conn = client.connect(addr).await.unwrap();
        let (mut ctrl_tx, _ctrl_rx) = conn.open_bi().await.unwrap();
        write_framed_msg(&mut ctrl_tx, &1u32).await.unwrap();

        let (mut clip_tx, clip_rx) = conn.open_bi().await.unwrap();
        write_framed_msg(&mut clip_tx, &BiStreamHeader::ClipboardBulk)
            .await
            .unwrap();
        let _ = clip_tx.set_priority(-10);
        let viewer_task = tokio::spawn(async move {
            let _ = viewer_handle.drive_bulk_io(clip_tx, clip_rx).await;
        });

        host_bulk_tx
            .send(OutboundBulkJob::Files {
                epoch: 1,
                roots: vec![src_file.clone()],
            })
            .await
            .unwrap();

        let received = tokio::task::spawn_blocking(move || {
            viewer_sig_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();

        match received {
            ClipSignal::RemoteFiles { top_paths } => {
                assert_eq!(top_paths.len(), 1);
                assert_eq!(
                    top_paths[0].file_name().and_then(|s| s.to_str()),
                    Some("测试 报告.pdf")
                );
                assert!(is_staged_by_lucidesk(&top_paths, &recv_root));
                assert_eq!(fs::read(&top_paths[0]).unwrap(), payload);
            }
            _ => panic!("expected RemoteFiles from host"),
        }

        let (mut extra_tx, mut extra_rx) = conn.open_bi().await.unwrap();
        write_framed_msg(
            &mut extra_tx,
            &BiStreamHeader::SecondaryDisplay { display_id: 2 },
        )
        .await
        .unwrap();
        let echoed: u32 = timeout(
            Duration::from_secs(3),
            read_framed_msg_limited(&mut extra_rx, 16),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(echoed, 99);

        drop(host_bulk_tx);
        viewer_task.abort();
        conn.close(0u32.into(), b"done");
        let _ = timeout(Duration::from_secs(3), host_task).await;
        let _ = fs::remove_dir_all(&test_base);
    }

    #[tokio::test]
    async fn bulk_chunked_image_and_directory_roundtrip_with_rolling_cleanup() {
        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_unit_{:08x}",
            rand::random::<u32>()
        ));
        let src_dir = test_base.join("src_tree");
        let recv_root = test_base.join("recv_staging");
        fs::create_dir_all(src_dir.join("nested/empty_dir")).unwrap();
        fs::create_dir_all(&recv_root).unwrap();

        let big_payload: Vec<u8> = (0..600 * 1024).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        fs::write(src_dir.join("bundle.bin"), &big_payload).unwrap();
        fs::write(src_dir.join("nested/readme.txt"), b"hello lucidesk stream3").unwrap();
        fs::write(src_dir.join("empty.dat"), b"").unwrap();

        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<ControlMsg>(8);
        let (sig_tx, sig_rx) = std_mpsc::channel::<ClipSignal>();
        let (bulk_tx, bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let progress_events = Arc::new(Mutex::new(Vec::new()));
        let prog_clone = progress_events.clone();

        let sender_handle = test_handle("test-tx", recv_root.clone(), None, None, None);
        let receiver_handle = test_handle(
            "test-rx",
            recv_root.clone(),
            Some(sig_tx),
            None,
            Some(Arc::new(move |p| {
                if let Some(ev) = p {
                    prog_clone.lock().unwrap().push(ev);
                }
            })),
        );
        let _keep_ctrl = ctrl_tx;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, s_write) = tokio::io::split(server_io);
        drop(c_read);
        drop(s_write);

        let tx_task = tokio::spawn(run_bulk_sender(sender_handle.clone(), c_write, bulk_rx));
        let rx_task = tokio::spawn(run_bulk_receiver(receiver_handle, s_read));

        let mut rgba = vec![0u8; 64 * 32 * 4];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            px[0] = (i & 0xFF) as u8;
            px[1] = ((i >> 3) & 0xFF) as u8;
            px[2] = 180;
            px[3] = 255;
        }
        let img_sha = canonical_rgba_sha256(64, 32, &rgba);
        bulk_tx
            .send(OutboundBulkJob::Image {
                epoch: 1,
                width: 64,
                height: 32,
                rgba: rgba.clone(),
                sha256: img_sha,
            })
            .await
            .unwrap();

        let (first_item, sig_rx) = tokio::task::spawn_blocking(move || {
            let item = sig_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            (item, sig_rx)
        })
        .await
        .unwrap();
        match first_item {
            ClipSignal::RemoteImage {
                width,
                height,
                rgba: got_rgba,
                sha256,
            } => {
                assert_eq!((width, height), (64, 32));
                assert_eq!(got_rgba, rgba);
                assert_eq!(sha256, img_sha);
            }
            _ => panic!("expected RemoteImage first"),
        }

        sender_handle.outbound_epoch.store(2, Ordering::Release);
        bulk_tx
            .send(OutboundBulkJob::Files {
                epoch: 2,
                roots: vec![src_dir.clone()],
            })
            .await
            .unwrap();
        drop(bulk_tx);

        tx_task.await.unwrap().unwrap();
        rx_task.await.unwrap().unwrap();

        let second = sig_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match second {
            ClipSignal::RemoteFiles { top_paths } => {
                assert_eq!(top_paths.len(), 1);
                let tree = &top_paths[0];
                assert!(is_staged_by_lucidesk(&top_paths, &recv_root));
                assert_eq!(fs::read(tree.join("bundle.bin")).unwrap(), big_payload);
                assert_eq!(
                    fs::read(tree.join("nested/readme.txt")).unwrap(),
                    b"hello lucidesk stream3"
                );
                assert_eq!(fs::read(tree.join("empty.dat")).unwrap(), b"");
                assert!(tree.join("nested/empty_dir").is_dir());
            }
            _ => panic!("expected RemoteFiles second"),
        }

        let events = progress_events.lock().unwrap();
        assert!(events
            .iter()
            .any(|e| e.kind == TransferKind::Image && e.completed));
        assert!(events
            .iter()
            .any(|e| e.kind == TransferKind::Files && e.completed));
        drop(events);

        let mut mgr = StagingManager::new(&recv_root, "roll");
        let mut created = Vec::new();
        for tid in 1..=5 {
            let d = mgr.begin_transfer(tid).unwrap();
            fs::write(d.join("a.txt"), b"x").unwrap();
            mgr.mark_completed(d.clone(), 1);
            created.push(d);
        }
        assert!(!created[0].exists());
        assert!(!created[1].exists());
        assert!(created[2].exists());
        assert!(created[3].exists());
        assert!(created[4].exists());
        mgr.cleanup_all();

        let _ = fs::remove_dir_all(&test_base);
    }
}
