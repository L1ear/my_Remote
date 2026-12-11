use anyhow::{bail, ensure, Context, Result};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, DecodedBgraTile, Tile444Cache,
};
use my_remote_net::{
    assistance::{bind_bridge, request},
    quic_transport::{QuicConnection, QuicViewerClient, RecvStream, DEFAULT_QUIC_PORT},
};
use my_remote_proto::{
    assistance::valid_code, read_framed_msg, read_framed_msg_limited, write_framed_msg,
    ClientHello, ColorMode, ControlMsg, FrameCodec, HostWelcome, InputEvent, KeymapProfile,
    PlatformOs, VideoFramePacket, DESKTOP_PROTOCOL_VERSION,
};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SCREEN_PIXELS: u64 = 4096 * 2304;
const CLIENT_NAME: &str = "Lucidesk Android";
const MAX_CONTROL_BYTES: usize = 1024 * 1024;

pub(crate) enum Target {
    Direct { address: SocketAddrV4, pair: String },
    Assistance { server: String, code: String },
}

impl Target {
    pub(crate) fn parse(relay: bool, address: &str, credential: &str) -> Result<Self> {
        let address = address.trim();
        let credential = credential.trim();
        if relay {
            ensure!(!address.is_empty(), "请输入协助服务器地址");
            ensure!(valid_code(credential), "请输入 8 位远控码");
            return Ok(Self::Assistance {
                server: address.to_owned(),
                code: credential.to_owned(),
            });
        }

        let address = address
            .parse::<SocketAddrV4>()
            .or_else(|_| {
                address
                    .parse::<Ipv4Addr>()
                    .map(|ip| SocketAddrV4::new(ip, DEFAULT_QUIC_PORT))
            })
            .context("请输入电脑 IPv4 地址或 IPv4:端口")?;
        ensure!(address.port() != 0, "请输入有效的端口");
        Ok(Self::Direct {
            address,
            pair: credential.to_owned(),
        })
    }
}

pub(crate) trait Listener {
    fn waiting_for_approval(&mut self) -> Result<()>;
    fn connected(&mut self, host: &HostWelcome) -> Result<()>;
    fn frame(&mut self, width: u32, height: u32, tiles: &[DecodedBgraTile]) -> Result<()>;
}

pub(crate) async fn run(
    target: Target,
    commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    match target {
        Target::Direct { address, pair } => {
            let (client, token) = QuicViewerClient::from_pairing_code(&pair)?;
            run_viewer(client, address.into(), token, commands, listener).await
        }
        Target::Assistance { server, code } => {
            listener.waiting_for_approval()?;
            let (relay, fingerprint, token) = request(&server, code, CLIENT_NAME.into()).await?;
            let client = QuicViewerClient::new_pinned(&fingerprint)?;
            let bridge = bind_bridge(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                client.local_addr()?.port(),
            )))
            .await?;
            let relay_address = bridge.local_addr()?;
            tokio::select! {
                result = relay.forward(bridge) => {
                    result?;
                    bail!("临时协助已结束")
                }
                result = run_viewer(client, relay_address, &token, commands, listener) => result,
            }
        }
    }
}

async fn run_viewer(
    client: QuicViewerClient,
    address: SocketAddr,
    token: &str,
    mut commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    let connection = ViewerConnection(
        timeout(CONNECT_TIMEOUT, client.connect(address))
            .await
            .context("连接电脑超时")??,
    );
    let conn = &connection.0;
    let (mut ctrl_send, mut ctrl_recv, welcome) = timeout(CONNECT_TIMEOUT, async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(
            &mut tx,
            &ClientHello {
                protocol_version: DESKTOP_PROTOCOL_VERSION,
                client_name: CLIENT_NAME.into(),
                client_os: PlatformOs::Other,
                auth_token: token.into(),
                preferred_color_mode: ColorMode::Yuv444,
                preferred_keymap: KeymapProfile::Native,
            },
        )
        .await?;
        let welcome: HostWelcome = read_framed_msg_limited(&mut rx, 4096).await?;
        Ok::<_, anyhow::Error>((tx, rx, welcome))
    })
    .await
    .context("等待电脑响应超时")??;
    ensure!(
        welcome.accepted,
        "电脑拒绝了本次连接（{}）",
        welcome.reason.as_deref().unwrap_or("未知原因")
    );
    screen_pixels(welcome.display_width, welcome.display_height)?;
    listener.connected(&welcome)?;

    // Keep the control stream open throughout the session. The host can send
    // cursor, display and clipboard messages even when the viewer ignores them.
    let input = async {
        let mut stream = conn.open_uni().await?;
        stream.set_priority(10)?;
        while let Some(events) = commands.recv().await {
            for event in events {
                write_framed_msg(&mut stream, &event).await?;
            }
        }
        Ok(())
    };
    let result = tokio::select! {
        result = drain_controls(&mut ctrl_recv) => result,
        result = input => result,
        result = receive_frames(conn, listener) => result,
        error = conn.closed() => Err(error.into()),
    };
    let _ = ctrl_send.finish();
    result
}

async fn drain_controls(stream: &mut RecvStream) -> Result<()> {
    loop {
        read_framed_msg_limited::<_, ControlMsg>(stream, MAX_CONTROL_BYTES).await?;
    }
}

async fn receive_frames(connection: &QuicConnection, listener: &mut impl Listener) -> Result<()> {
    let mut stream = timeout(CONNECT_TIMEOUT, connection.accept_uni())
        .await
        .context("等待电脑画面超时")??;
    let mut cache = Tile444Cache::new();
    let first_frame = timeout(CONNECT_TIMEOUT, read_framed_msg(&mut stream))
        .await
        .context("等待电脑首帧超时")??;
    deliver_frame(&first_frame, &mut cache, listener)?;
    loop {
        let packet = read_framed_msg(&mut stream).await?;
        deliver_frame(&packet, &mut cache, listener)?;
    }
}

struct ViewerConnection(QuicConnection);

impl Drop for ViewerConnection {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"viewer closed");
    }
}

fn screen_pixels(width: u32, height: u32) -> Result<u64> {
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        (1..=MAX_SCREEN_PIXELS).contains(&pixels) && width <= 8192 && height <= 8192,
        "手机端不支持当前桌面尺寸 {width}×{height}"
    );
    Ok(pixels)
}

fn deliver_frame(
    packet: &VideoFramePacket,
    cache: &mut Tile444Cache,
    listener: &mut impl Listener,
) -> Result<()> {
    let pixels = screen_pixels(packet.screen_width, packet.screen_height)?;
    let tiles = match packet.codec {
        FrameCodec::Lossless444BatchZstd => {
            let updates = packet.tiles.get(1..).context("画面缺少瓦片头")?;
            validate_updates(updates, packet, pixels)?;
            decode_batch_packet_with_cache(packet, cache)?.0
        }
        FrameCodec::Lossless444TileZstd => {
            validate_updates(&packet.tiles, packet, pixels)?;
            decode_packet_tiles_parallel(packet)?
        }
        _ => bail!("电脑发送了手机端无法显示的画面格式"),
    };
    if !tiles.is_empty() {
        listener.frame(packet.screen_width, packet.screen_height, &tiles)?;
    }
    Ok(())
}

fn validate_updates(
    tiles: &[my_remote_proto::EncodedTile],
    packet: &VideoFramePacket,
    pixels: u64,
) -> Result<()> {
    let mut changed = 0u64;
    for tile in tiles {
        let rect = tile.rect;
        ensure!(
            rect.width > 0
                && rect.height > 0
                && rect
                    .x
                    .checked_add(rect.width)
                    .is_some_and(|x| x <= packet.screen_width)
                && rect
                    .y
                    .checked_add(rect.height)
                    .is_some_and(|y| y <= packet.screen_height),
            "画面瓦片超出桌面范围"
        );
        changed += u64::from(rect.width) * u64::from(rect.height);
        ensure!(changed <= pixels, "画面瓦片超出单帧尺寸");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_media::tile_codec::Tile444Encoder;
    use my_remote_net::quic_transport::QuicHostServer;

    struct TestListener {
        connected: bool,
        displayed_frames: usize,
        input: mpsc::Sender<Vec<InputEvent>>,
    }

    impl Listener for TestListener {
        fn waiting_for_approval(&mut self) -> Result<()> {
            unreachable!("A direct connection does not contact the relay")
        }

        fn connected(&mut self, host: &HostWelcome) -> Result<()> {
            assert_eq!(host.host_name, "Test desktop");
            self.connected = true;
            Ok(())
        }

        fn frame(&mut self, width: u32, height: u32, tiles: &[DecodedBgraTile]) -> Result<()> {
            assert!(self.connected);
            assert_eq!((width, height), (2, 2));
            assert_eq!(&tiles[0].bgra[..4], &[0x12, 0x34, 0x56, 255]);
            self.displayed_frames += 1;
            self.input.try_send(crate::input::pointer(1, 1, 1, 0))?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn direct_pair_receives_desktop_and_sends_click() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let pair = format!("{}.test-token", server.certificate_fingerprint());
        let target = Target::parse(false, &server.local_addr().to_string(), &pair)?;
        let (commands, inbox) = mpsc::channel(4);
        let mut listener = TestListener {
            connected: false,
            displayed_frames: 0,
            input: commands,
        };

        let host = async {
            let conn = server
                .accept()
                .await
                .context("test listener closed")?
                .await?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let hello: ClientHello = read_framed_msg_limited(&mut rx, 4096).await?;
            assert_eq!(hello.auth_token, "test-token");
            assert_eq!(hello.protocol_version, DESKTOP_PROTOCOL_VERSION);
            assert_eq!(hello.preferred_color_mode, ColorMode::Yuv444);
            write_framed_msg(
                &mut tx,
                &HostWelcome {
                    accepted: true,
                    reason: None,
                    protocol_version: DESKTOP_PROTOCOL_VERSION,
                    host_name: "Test desktop".into(),
                    host_os: PlatformOs::Windows,
                    display_width: 2,
                    display_height: 2,
                    active_color_mode: ColorMode::Yuv444,
                    capabilities: my_remote_proto::HostCapabilities::default(),
                },
            )
            .await?;

            let frame = [0x12, 0x34, 0x56, 255].repeat(4);
            let (packet, _) = Tile444Encoder::new(32, 1)
                .encode_batch_with_damage(1, 1, 2, 2, &frame, true, false, &[], None)?
                .context("test frame missing")?;
            let mut video = conn.open_uni().await?;
            write_framed_msg(&mut video, &packet).await?;

            let mut input = conn.accept_uni().await?;
            for event in crate::input::pointer(1, 1, 1, 0) {
                assert_eq!(read_framed_msg::<_, InputEvent>(&mut input).await?, event);
            }
            conn.close(0u32.into(), b"test finished");
            Ok::<_, anyhow::Error>(())
        };
        let (host_result, viewer_result) = timeout(Duration::from_secs(6), async {
            tokio::join!(host, run(target, inbox, &mut listener))
        })
        .await?;
        host_result?;
        assert!(viewer_result.is_err(), "Host closed the test connection");
        assert_eq!(listener.displayed_frames, 1);
        Ok(())
    }
}
