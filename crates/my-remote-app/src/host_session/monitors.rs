//! 被控端副屏目录管理、分辨率热切换与子流多路分发（副屏视频流 + 文件传输流）。

use super::audio_pipeline::HostAudioController;
use super::video_pipeline::{video, VideoOutput, VideoSettings};
use super::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};
use crate::clipboard::ClipboardSyncHandle;
use crate::file_transfer;
use anyhow::{ensure, Context, Result};
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::{QuicConnection, RecvStream, SendStream};
use my_remote_proto::{
    read_framed_msg_limited, write_framed_msg, BiStreamHeader, DisplayInputArea, RemoteMonitor,
    MAX_ADDITIONAL_DISPLAYS,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::{task::JoinSet, time::timeout};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DisplaySource {
    #[cfg(test)]
    Synthetic,
    #[cfg(windows)]
    Windows([u16; 32]),
    #[cfg(target_os = "macos")]
    MacOs(u32),
}

pub(super) type DisplayCatalog = Arc<RwLock<Vec<(RemoteMonitor, DisplaySource)>>>;

impl DisplaySource {
    fn open(self) -> Result<Box<dyn ScreenCapturer>> {
        match self {
            #[cfg(test)]
            Self::Synthetic => Ok(Box::new(my_remote_media::SyntheticCodeCapturer::new(
                320, 180,
            ))),
            #[cfg(windows)]
            Self::Windows(id) => Ok(Box::new(my_remote_media::dxgi::DxgiCapturer::for_display(
                id,
            )?)),
            #[cfg(target_os = "macos")]
            Self::MacOs(id) => Ok(Box::new(
                my_remote_media::macos_capture::MacOsCapturer::for_display(id)?,
            )),
        }
    }
}

pub(super) fn available() -> Vec<(RemoteMonitor, DisplaySource)> {
    #[cfg(windows)]
    let native = my_remote_media::dxgi::additional_displays().map(|list| {
        list.into_iter()
            .map(|(id, w, h)| (DisplaySource::Windows(id), w, h))
            .collect()
    });
    #[cfg(target_os = "macos")]
    let native = my_remote_media::macos_capture::additional_displays().map(|list| {
        list.into_iter()
            .map(|(id, w, h)| (DisplaySource::MacOs(id), w, h))
            .collect()
    });
    #[cfg(not(any(windows, target_os = "macos")))]
    let native: Result<Vec<(DisplaySource, u32, u32)>> = Ok(Vec::new());

    let native: Vec<(DisplaySource, u32, u32)> = native.unwrap_or_else(|err| {
        tracing::warn!("无法列出副屏: {err:#}");
        Vec::new()
    });
    native
        .into_iter()
        .filter(|&(_, w, h)| crate::desktop_size_supported((w, h)))
        .take(MAX_ADDITIONAL_DISPLAYS)
        .enumerate()
        .map(|(i, (source, width, height))| {
            (
                RemoteMonitor {
                    id: i as u32 + 2,
                    width,
                    height,
                },
                source,
            )
        })
        .collect()
}

/// 动态重新枚举副屏列表并更新共享目录：保留仍在线副屏的原有 `id`，为新出现的虚拟屏分配最小空闲编号
pub(super) fn refresh_catalog(catalog: &DisplayCatalog) -> Vec<RemoteMonitor> {
    let fresh = available();
    let mut guard = write_unpoisoned(catalog);
    let mut used_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut updated: Vec<(RemoteMonitor, DisplaySource)> = Vec::with_capacity(fresh.len());

    let mut pending: Vec<(RemoteMonitor, DisplaySource)> = Vec::new();
    for (mon, src) in fresh {
        if let Some((old_mon, _)) = guard.iter().find(|(_, old_src)| *old_src == src) {
            used_ids.insert(old_mon.id);
            updated.push((
                RemoteMonitor {
                    id: old_mon.id,
                    width: mon.width,
                    height: mon.height,
                },
                src,
            ));
        } else {
            pending.push((mon, src));
        }
    }

    let max_id = MAX_ADDITIONAL_DISPLAYS as u32 + 1;
    for (mon, src) in pending {
        let Some(next_id) = (2..=max_id).find(|id| !used_ids.contains(id)) else {
            break;
        };
        used_ids.insert(next_id);
        updated.push((
            RemoteMonitor {
                id: next_id,
                width: mon.width,
                height: mon.height,
            },
            src,
        ));
    }

    updated.sort_by_key(|(m, _)| m.id);
    let list: Vec<RemoteMonitor> = updated.iter().map(|(m, _)| *m).collect();
    *guard = updated;
    list
}

/// 实时切换指定副屏 (`display_id >= 2`，含虚拟扩展副屏与物理副屏) 的分辨率并返回最新副屏列表
pub(super) fn set_monitor_resolution(
    catalog: &DisplayCatalog,
    display_id: u32,
    width: u32,
    height: u32,
) -> Result<Vec<RemoteMonitor>> {
    let source = read_unpoisoned(catalog)
        .iter()
        .find(|(m, _)| m.id == display_id)
        .map(|(_, s)| *s)
        .context("目标副屏不在当前显示器列表中")?;
    match source {
        #[cfg(windows)]
        DisplaySource::Windows(dev_name) => {
            my_remote_media::display_control::set_device_resolution_by_name(
                &dev_name, width, height,
            )?;
            std::thread::sleep(Duration::from_millis(120));
            Ok(refresh_catalog(catalog))
        }
        #[cfg(not(windows))]
        #[allow(unreachable_patterns)]
        _ => {
            let _ = (width, height);
            anyhow::bail!("当前远端平台暂不支持动态切换副屏分辨率")
        }
        #[cfg(all(windows, test))]
        DisplaySource::Synthetic => Ok(refresh_catalog(catalog)),
    }
}

pub(super) type InputArea = Arc<Mutex<Option<DisplayInputArea>>>;
pub(super) type DisplayInputs = Arc<Mutex<HashMap<u32, InputArea>>>;

pub(super) fn input_area(inputs: &DisplayInputs, id: u32) -> Option<DisplayInputArea> {
    let area = lock_unpoisoned(inputs).get(&id)?.clone();
    let current = *lock_unpoisoned(&area);
    current
}

struct OpenDisplay {
    id: u32,
    inputs: DisplayInputs,
    area: InputArea,
}

impl OpenDisplay {
    fn register(inputs: DisplayInputs, id: u32) -> Result<Self> {
        let area = InputArea::default();
        {
            let mut map = lock_unpoisoned(&inputs);
            ensure!(!map.contains_key(&id), "该副屏已打开");
            map.insert(id, area.clone());
        }
        Ok(Self { id, inputs, area })
    }
}

impl Drop for OpenDisplay {
    fn drop(&mut self) {
        lock_unpoisoned(&self.inputs).remove(&self.id);
    }
}

/// 统一 v17 双向子流路由器：读取首帧显式 `BiStreamHeader`，将剪贴板大文件流、副屏视频流、文件传输流与双向音频流彻底解耦。
pub(super) async fn serve_substreams(
    conn: &QuicConnection,
    trusted_session: bool,
    catalog: DisplayCatalog,
    inputs: DisplayInputs,
    settings: VideoSettings,
    clipboard_sync: Option<Arc<ClipboardSyncHandle>>,
    files: Option<file_transfer::Server>,
    audio: Option<Arc<HostAudioController>>,
) -> Result<()> {
    let cancel = settings.cancel.clone();
    let clipboard_bound = Arc::new(AtomicBool::new(false));
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            incoming = conn.accept_bi() => {
                let (send, mut recv) = incoming?;
                let catalog = catalog.clone();
                let inputs = inputs.clone();
                let settings = settings.clone();
                let clipboard_sync = clipboard_sync.clone();
                let clipboard_bound = clipboard_bound.clone();
                let files = files.clone();
                let audio = audio.clone();
                let cancel_sub = cancel.clone();
                streams.spawn(async move {
                    let result = async {
                        let header: BiStreamHeader = timeout(
                            Duration::from_secs(5),
                            read_framed_msg_limited(&mut recv, 64),
                        )
                        .await??;
                        match header {
                            BiStreamHeader::ClipboardBulk => {
                                let sync = clipboard_sync.context("当前会话未启用剪贴板大文件流")?;
                                ensure!(
                                    !clipboard_bound.swap(true, Ordering::AcqRel),
                                    "剪贴板双向流已绑定，拒绝重复通道"
                                );
                                tracing::info!("剪贴板双向大文件通道已建立 (host)");
                                let _ = send.set_priority(-10);
                                tokio::select! {
                                    _ = cancel_sub.cancelled() => Ok(()),
                                    res = sync.drive_bulk_io(send, recv) => res,
                                }
                            }
                            BiStreamHeader::SecondaryDisplay { display_id } => {
                                ensure!(trusted_session, "临时协助会话不支持多屏扩展通道");
                                stream(send, recv, display_id, &catalog, inputs, settings).await
                            }
                            BiStreamHeader::FileTransfer => {
                                files.context("当前会话未启用文件传输")?.serve(send, recv).await
                            }
                            BiStreamHeader::Audio => {
                                audio
                                    .context("当前会话未启用远程音频通道")?
                                    .serve_audio_stream(send, recv)
                                    .await
                            }
                        }
                    }
                    .await;
                    if let Err(err) = result {
                        tracing::debug!("桌面会话子通道结束: {err:#}");
                    }
                });
            }
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
        }
    }
    streams.shutdown().await;
    Ok(())
}

async fn stream(
    mut send: SendStream,
    mut recv: RecvStream,
    display_id: u32,
    catalog: &DisplayCatalog,
    inputs: DisplayInputs,
    settings: VideoSettings,
) -> Result<()> {
    let cancel = settings.cancel.clone();
    let mut unexpected = [0u8; 1];
    let setup = async {
        let source = read_unpoisoned(catalog)
            .iter()
            .find(|(monitor, _)| monitor.id == display_id)
            .map(|(_, source)| *source)
            .context("副屏不在当前会话的显示器列表中")?;
        let display = OpenDisplay::register(inputs, display_id)?;
        let capture = tokio::task::spawn_blocking(move || source.open()).await??;
        let size = capture.display_size();
        ensure!(
            crate::desktop_size_supported(size),
            "不支持的远端副屏尺寸 {}×{}",
            size.0,
            size.1
        );
        Ok::<_, anyhow::Error>((display, capture, size))
    };
    let setup = tokio::select! {
        setup = setup => setup,
        _ = recv.read(&mut unexpected) => return Ok(()),
        _ = cancel.cancelled() => return Ok(()),
    };

    let welcome = setup
        .as_ref()
        .map(|(_, _, size)| *size)
        .map_err(|err| format!("{err:#}"));
    write_framed_msg(&mut send, &welcome).await?;
    let (display, capture, _) = setup?;
    tokio::select! {
        result = video(
            &mut send,
            capture,
            settings,
            VideoOutput::Secondary { display_id, area: display.area.clone() },
        ) => result,
        _ = recv.read(&mut unexpected) => Ok(()),
        _ = cancel.cancelled() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_session::video_pipeline::{color_mode_to_u8, video_encoder_config};
    use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
    use my_remote_proto::{read_framed_msg, ColorMode, StreamQuality, VideoFramePacket};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8};

    #[test]
    fn stream_quality_sets_the_encoder_target_and_preserves_legacy_defaults() {
        let defaults = video_encoder_config(3840, 2160, Some(StreamQuality::default()));
        assert_eq!((defaults.bitrate_bps, defaults.max_fps), (8_000_000, 60));
        assert!(defaults.use_target_bitrate);

        let quality = StreamQuality {
            bitrate_mbps: 4,
            max_fps: 15,
        };
        assert!(quality.is_supported());
        assert!(!StreamQuality {
            max_fps: 0,
            ..quality
        }
        .is_supported());
        let slower = video_encoder_config(3840, 2160, Some(quality));
        assert_eq!((slower.bitrate_bps, slower.max_fps), (4_000_000, 15));

        let legacy = video_encoder_config(3840, 2160, None);
        assert_eq!((legacy.bitrate_bps, legacy.max_fps), (36_000_000, 60));
        assert!(!legacy.use_target_bitrate);
    }

    #[tokio::test]
    async fn secondary_stream_closes_without_closing_primary_connection() -> Result<()> {
        timeout(Duration::from_secs(15), async {
            let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
            let addr = server.local_addr();
            let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
            let inputs = DisplayInputs::default();
            let host_inputs = inputs.clone();
            let host = tokio::spawn(async move {
                let conn = server.accept().await.context("listener closed")?.await?;
                let (mut primary_tx, mut primary_rx) = conn.accept_bi().await?;
                let primary = async {
                    while let Ok(value) = read_framed_msg::<_, u32>(&mut primary_rx).await {
                        write_framed_msg(&mut primary_tx, &value).await?;
                    }
                    Ok::<(), anyhow::Error>(())
                };
                let catalog = Arc::new(RwLock::new(vec![(
                    RemoteMonitor {
                        id: 2,
                        width: 320,
                        height: 180,
                    },
                    DisplaySource::Synthetic,
                )]));
                let stop = tokio_util::sync::CancellationToken::new();
                let settings = VideoSettings {
                    mode: Arc::new(AtomicU8::new(color_mode_to_u8(ColorMode::Yuv444))),
                    last_input_us: Arc::new(AtomicU64::new(crate::now_us())),
                    left_button_down: Arc::new(AtomicBool::new(false)),
                    quality_by_display: Arc::from([
                        tokio::sync::watch::channel(StreamQuality::default()).0,
                        tokio::sync::watch::channel(StreamQuality {
                            bitrate_mbps: 4,
                            max_fps: 15,
                        })
                        .0,
                    ]),
                    baked_cursors: Arc::new(Mutex::new(HashMap::new())),
                    cancel: stop.clone(),
                    video_workers: tokio_util::task::TaskTracker::new(),
                };
                let files = file_transfer::Server::for_test(stop.clone());
                let _file_scope = stop.drop_guard();
                tokio::select! {
                    res = primary => res,
                    res = serve_substreams(&conn, true, catalog, host_inputs, settings, None, Some(files), None) => res,
                    _ = conn.closed() => Ok(()),
                }
            });
            let conn = client.connect(addr).await?;
            let (mut primary_tx, mut primary_rx) = conn.open_bi().await?;
            write_framed_msg(&mut primary_tx, &1u32).await?;
            assert_eq!(read_framed_msg::<_, u32>(&mut primary_rx).await?, 1);
            let files = file_transfer::Client::new(conn.clone());
            let folder = tempfile::tempdir()?;
            std::fs::write(folder.path().join("test.txt"), b"test")?;
            #[cfg(unix)]
            let path = folder.path().canonicalize()?;
            #[cfg(windows)]
            let path = folder.path().to_owned();

            for _ in 0..2 {
                let (mut display_tx, mut display_rx) = conn.open_bi().await?;
                write_framed_msg(&mut display_tx, &BiStreamHeader::SecondaryDisplay { display_id: 2 }).await?;
                let reply: std::result::Result<(u32, u32), String> =
                    read_framed_msg(&mut display_rx).await?;
                assert_eq!(reply, Ok((320, 180)));
                let frame: VideoFramePacket = read_framed_msg(&mut display_rx).await?;
                assert_eq!((frame.screen_width, frame.screen_height), (320, 180));
                let listing = files
                    .list(true, Some(path.to_string_lossy().into_owned()), None)
                    .await?;
                assert_eq!(listing.entries[0].key.name, "test.txt");
                let next_frame: VideoFramePacket = read_framed_msg(&mut display_rx).await?;
                let delta_us = next_frame.timestamp_us.saturating_sub(frame.timestamp_us);
                assert!(
                    delta_us >= 60_000,
                    "the secondary stream should honor its own 15 FPS limit (delta_us={delta_us})"
                );
                display_tx.finish()?;
                drop(display_rx);
                while lock_unpoisoned(&inputs).contains_key(&2) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }

            write_framed_msg(&mut primary_tx, &3u32).await?;
            assert_eq!(read_framed_msg::<_, u32>(&mut primary_rx).await?, 3);
            conn.close(0u32.into(), b"test complete");
            let _ = host.await?;
            Ok(())
        })
        .await?
    }
}
