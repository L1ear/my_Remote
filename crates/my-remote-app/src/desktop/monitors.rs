use super::{video, ScreenCapturer};
use anyhow::{ensure, Context, Result};
use my_remote_net::quic_transport::{QuicConnection, RecvStream, SendStream};
use my_remote_proto::{
    read_framed_msg_limited, write_framed_msg, DisplayInputArea, RemoteMonitor,
    MAX_ADDITIONAL_DISPLAYS,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::{task::JoinSet, time::timeout};

#[derive(Clone, Copy)]
pub(super) enum DisplaySource {
    #[cfg(test)]
    Synthetic,
    #[cfg(windows)]
    Windows([u16; 32]),
    #[cfg(target_os = "macos")]
    MacOs(u32),
}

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

type InputArea = Arc<Mutex<Option<DisplayInputArea>>>;
pub(super) type DisplayInputs = Arc<Mutex<HashMap<u32, InputArea>>>;

pub(super) fn input_area(inputs: &DisplayInputs, id: u32) -> Option<DisplayInputArea> {
    let area = inputs.lock().unwrap().get(&id)?.clone();
    let current = *area.lock().unwrap();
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
            let mut map = inputs.lock().unwrap();
            ensure!(!map.contains_key(&id), "该副屏已打开");
            map.insert(id, area.clone());
        }
        Ok(Self { id, inputs, area })
    }
}

impl Drop for OpenDisplay {
    fn drop(&mut self) {
        self.inputs.lock().unwrap().remove(&self.id);
    }
}

#[derive(Clone)]
pub(super) struct VideoSettings {
    pub mode: Arc<AtomicU8>,
    pub last_input_us: Arc<AtomicU64>,
    pub left_button_down: Arc<AtomicBool>,
}

pub(super) async fn serve(
    conn: &QuicConnection,
    catalog: &[(RemoteMonitor, DisplaySource)],
    inputs: DisplayInputs,
    settings: VideoSettings,
) -> Result<()> {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            incoming = conn.accept_bi() => {
                let (send, recv) = incoming?;
                let catalog = catalog.to_vec();
                let inputs = inputs.clone();
                let settings = settings.clone();
                streams.spawn(async move {
                    if let Err(err) = stream(send, recv, &catalog, inputs, settings).await {
                        tracing::debug!("副屏串流结束: {err:#}");
                    }
                });
            }
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
        }
    }
}

async fn stream(
    mut send: SendStream,
    mut recv: RecvStream,
    catalog: &[(RemoteMonitor, DisplaySource)],
    inputs: DisplayInputs,
    settings: VideoSettings,
) -> Result<()> {
    let display_id: u32 = timeout(
        Duration::from_secs(5),
        read_framed_msg_limited(&mut recv, 16),
    )
    .await??;
    let mut unexpected = [0u8; 1];
    let setup = async {
        let (_, source) = catalog
            .iter()
            .find(|(monitor, _)| monitor.id == display_id)
            .context("副屏不在当前会话的显示器列表中")?;
        let source = *source;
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
    };

    let welcome = setup
        .as_ref()
        .map(|(_, _, size)| *size)
        .map_err(|err| format!("{err:#}"));
    write_framed_msg(&mut send, &welcome).await?;
    let (display, capture, size) = setup?;
    let packed = (u64::from(size.0) << 32) | u64::from(size.1);
    tokio::select! {
        result = video(
            &mut send, capture, settings.mode, Arc::new(AtomicBool::new(false)),
            settings.last_input_us, settings.left_button_down, Arc::new(AtomicU64::new(packed)),
            Arc::new(AtomicU64::new(0)), Some(display.area.clone()),
        ) => result,
        _ = recv.read(&mut unexpected) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
    use my_remote_proto::{read_framed_msg, ColorMode, VideoFramePacket};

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
                let catalog = [(
                    RemoteMonitor {
                        id: 2,
                        width: 320,
                        height: 180,
                    },
                    DisplaySource::Synthetic,
                )];
                let settings = VideoSettings {
                    mode: Arc::new(AtomicU8::new(super::super::color_mode_to_u8(
                        ColorMode::Yuv444,
                    ))),
                    last_input_us: Arc::new(AtomicU64::new(crate::now_us())),
                    left_button_down: Arc::new(AtomicBool::new(false)),
                };
                tokio::select! {
                    res = primary => res,
                    res = serve(&conn, &catalog, host_inputs, settings) => res,
                    _ = conn.closed() => Ok(()),
                }
            });
            let conn = client.connect(addr).await?;
            let (mut primary_tx, mut primary_rx) = conn.open_bi().await?;
            write_framed_msg(&mut primary_tx, &1u32).await?;
            assert_eq!(read_framed_msg::<_, u32>(&mut primary_rx).await?, 1);

            for _ in 0..2 {
                let (mut display_tx, mut display_rx) = conn.open_bi().await?;
                write_framed_msg(&mut display_tx, &2u32).await?;
                let reply: std::result::Result<(u32, u32), String> =
                    read_framed_msg(&mut display_rx).await?;
                assert_eq!(reply, Ok((320, 180)));
                let frame: VideoFramePacket = read_framed_msg(&mut display_rx).await?;
                assert_eq!((frame.screen_width, frame.screen_height), (320, 180));
                display_tx.finish()?;
                drop(display_rx);
                while inputs.lock().unwrap().contains_key(&2) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }

            write_framed_msg(&mut primary_tx, &3u32).await?;
            assert_eq!(read_framed_msg::<_, u32>(&mut primary_rx).await?, 3);
            conn.close(0u32.into(), b"test complete");
            // The server may observe the close in either its control or stream loop.
            let _ = host.await?;
            Ok(())
        })
        .await?
    }
}
