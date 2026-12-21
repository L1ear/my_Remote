use anyhow::{bail, ensure, Context, Result};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, DecodedBgraTile, Tile444Cache,
};
use my_remote_net::{
    assistance::{bind_bridge, request},
    mobile::{self, DIRECT_TIMEOUT},
    quic_transport::{QuicConnection, QuicViewerClient, RecvStream, DEFAULT_QUIC_PORT},
};
use my_remote_proto::{
    assistance::valid_code, read_framed_msg, read_framed_msg_limited, write_framed_msg,
    mobile::{Auth, Decision, Desktop, Invite, SavedDesktop},
    ClientHello, ColorMode, ControlMsg, FrameCodec, HostWelcome, InputEvent, KeymapProfile,
    PlatformOs, SessionMode, VideoFramePacket, DESKTOP_PROTOCOL_VERSION,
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
    MobilePair { invite: Invite, phone: String },
    MobileSaved(SavedDesktop),
}

impl Target {
    pub(crate) fn parse_mode(mode: i32, address: &str, credential: &str) -> Result<Self> {
        match mode {
            0 | 1 => Self::parse(mode == 1, address, credential),
            2 => Ok(Self::MobilePair {
                invite: mobile::parse_invite(address)?,
                phone: credential.chars().take(48).collect(),
            }),
            3 => {
                ensure!(address.len() <= 1024, "保存的电脑信息过长");
                let saved: SavedDesktop = serde_json::from_str(address).context("保存的电脑信息损坏")?;
                mobile::validate_desktop(&saved.desktop)?;
                ensure!(mobile::valid_credential(&saved.credential), "保存的手机凭据无效");
                Ok(Self::MobileSaved(saved))
            }
            _ => bail!("未知的连接类型"),
        }
    }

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
    fn transport(&mut self, _message: &str) -> Result<()> { Ok(()) }
    fn save_binding(&mut self, _saved: &SavedDesktop) -> Result<()> { Ok(()) }
    fn connected(&mut self, host: &HostWelcome) -> Result<()>;
    fn frame(&mut self, width: u32, height: u32, tiles: &[DecodedBgraTile]) -> Result<()>;
}

pub(crate) async fn run(
    target: Target,
    session_mode: SessionMode,
    commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    match target {
        Target::Direct { address, pair } => {
            let (client, token) = QuicViewerClient::from_pairing_code(&pair)?;
            run_viewer(client, address.into(), token, session_mode, commands, listener).await
        }
        Target::MobilePair { invite, phone } => {
            let credential = mobile::random_credential();
            let auth = Auth::Pair { code: invite.code, phone, credential: credential.clone() };
            let saved = SavedDesktop { desktop: invite.desktop, credential };
            run_mobile(saved, auth, true, commands, listener).await
        }
        Target::MobileSaved(saved) => {
            let auth = Auth::Reconnect { credential: saved.credential.clone() };
            run_mobile(saved, auth, false, commands, listener).await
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
                result = run_viewer(
                    client,
                    relay_address,
                    &token,
                    SessionMode::Desktop,
                    commands,
                    listener,
                ) => result,
            }
        }
    }
}

async fn run_mobile(
    saved: SavedDesktop,
    auth: Auth,
    pairing: bool,
    commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    let Desktop { fingerprint, direct, relay, .. } = &saved.desktop;
    let client = QuicViewerClient::new_pinned(fingerprint)?;
    listener.transport("正在尝试直连…")?;
    let local_result = match direct {
        Some(address) => timeout(DIRECT_TIMEOUT, client.connect((*address).into())).await.ok().and_then(Result::ok),
        None => None,
    };
    if let Some(conn) = local_result {
        return run_mobile_session(conn, &saved, &auth, pairing, commands, listener).await;
    }
    let relay = relay.as_ref().context("局域网直连失败，当前版本未预置手机中继")?;
    listener.transport("正在联系电脑…")?;
    let proof = match &auth {
        Auth::Pair { code, .. } => mobile::hex_digest(code.as_bytes()),
        Auth::Reconnect { credential } => mobile::hex_digest(credential.as_bytes()),
    };
    let mut socket = mobile::join(&relay.endpoint, &relay.route, proof).await?;
    let direct = timeout(CONNECT_TIMEOUT, mobile::negotiate(&relay.endpoint, &mut socket))
        .await
        .context("等待中继响应超时")??;
    let loopback = mobile::loopback(client.local_addr()?.port());
    let relay_bridge = bind_bridge(loopback).await?;
    let relay_address = relay_bridge.local_addr()?;

    let session = async {
        if let Some(direct) = direct {
            listener.transport("正在尝试跨网直连…")?;
            let bridge = bind_bridge(loopback).await?;
            let address = bridge.local_addr()?;
            let forward = direct.forward(bridge);
            tokio::pin!(forward);
            let connected = tokio::select! {
                result = timeout(DIRECT_TIMEOUT, client.connect(address)) => result.ok().and_then(Result::ok),
                _ = &mut forward => None,
            };
            if let Some(conn) = connected {
                return tokio::select! {
                    result = run_mobile_session(conn, &saved, &auth, pairing, commands, listener) => result,
                    _ = &mut forward => bail!("跨网直连已断开"),
                };
            }
        }
        listener.transport("直连未建立，正在使用中继…")?;
        let conn = timeout(CONNECT_TIMEOUT, client.connect(relay_address))
            .await
            .context("中继连接电脑超时")??;
        run_mobile_session(conn, &saved, &auth, pairing, commands, listener).await
    };
    tokio::select! {
        result = socket.forward(relay_bridge) => {
            result?;
            bail!("手机中继已断开");
        }
        result = session => result,
    }
}

async fn run_mobile_session(
    conn: QuicConnection,
    saved: &SavedDesktop,
    auth: &Auth,
    pairing: bool,
    commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    let connection = ViewerConnection(conn);
    let (mut tx, mut rx) = connection.0.open_bi().await?;
    write_framed_msg(&mut tx, auth).await?;
    tx.finish()?;
    let mut decision: Decision = timeout(CONNECT_TIMEOUT, read_framed_msg_limited(&mut rx, 1024)).await??;
    if matches!(decision, Decision::WaitingForApproval) && pairing {
        listener.waiting_for_approval()?;
        decision = timeout(Duration::from_secs(125), read_framed_msg_limited(&mut rx, 1024))
            .await
            .context("等待电脑确认超时")??;
    }
    match decision {
        Decision::Accepted => {}
        Decision::Rejected(reason) => bail!("{reason}"),
        Decision::WaitingForApproval => bail!("电脑未完成授权"),
    }
    if pairing {
        listener.save_binding(saved)?;
    }
    run_viewer_connected(&connection.0, &saved.credential, SessionMode::Desktop, commands, listener).await
}

async fn run_viewer(
    client: QuicViewerClient,
    address: SocketAddr,
    token: &str,
    session_mode: SessionMode,
    commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
    let connection = ViewerConnection(
        timeout(CONNECT_TIMEOUT, client.connect(address))
            .await
            .context("连接电脑超时")??,
    );
    run_viewer_connected(&connection.0, token, session_mode, commands, listener).await
}

async fn run_viewer_connected(
    conn: &QuicConnection,
    token: &str,
    session_mode: SessionMode,
    mut commands: mpsc::Receiver<Vec<InputEvent>>,
    listener: &mut impl Listener,
) -> Result<()> {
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
                force_takeover: false,
                session_mode,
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
        let msg = read_framed_msg_limited::<_, ControlMsg>(stream, MAX_CONTROL_BYTES).await?;
        if let ControlMsg::SessionKicked { reason, .. } = msg {
            bail!("{reason}");
        }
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
                    busy_by: None,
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
            tokio::join!(host, run(target, SessionMode::Desktop, inbox, &mut listener))
        })
        .await?;
        host_result?;
        assert!(viewer_result.is_err(), "Host closed the test connection");
        assert_eq!(listener.displayed_frames, 1);
        Ok(())
    }

    #[tokio::test]
    async fn extended_display_handshake_sends_mode_and_receives_frames() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let pair = format!("{}.ext-token", server.certificate_fingerprint());
        let target = Target::parse(false, &server.local_addr().to_string(), &pair)?;
        let (commands, inbox) = mpsc::channel(4);
        let mut listener = TestListener {
            connected: false,
            displayed_frames: 0,
            input: commands,
        };
        let expected_mode = SessionMode::ExtendedDisplay {
            width: 2400,
            height: 1080,
            dpi_scale: 150,
        };

        let host = async {
            let conn = server
                .accept()
                .await
                .context("test listener closed")?
                .await?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let hello: ClientHello = read_framed_msg_limited(&mut rx, 4096).await?;
            assert_eq!(hello.auth_token, "ext-token");
            assert_eq!(hello.session_mode, expected_mode);
            assert!(!hello.force_takeover);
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
                    busy_by: None,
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
            conn.close(0u32.into(), b"ext test finished");
            Ok::<_, anyhow::Error>(())
        };
        let (host_result, viewer_result) = timeout(Duration::from_secs(6), async {
            tokio::join!(host, run(target, expected_mode, inbox, &mut listener))
        })
        .await?;
        host_result?;
        assert!(viewer_result.is_err(), "Host closed the test connection");
        assert_eq!(listener.displayed_frames, 1);
        Ok(())
    }
}
