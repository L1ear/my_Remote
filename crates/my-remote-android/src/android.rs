use crate::{
    input, mesh,
    session::{self, Listener, SessionCommand, Target, STATUS_CLOSED},
    yuv,
};
use anyhow::{anyhow, Result};
use jni::{
    objects::{GlobalRef, JByteBuffer, JClass, JIntArray, JObject, JString, JValue},
    sys::{jboolean, jint, jlong, JNI_FALSE, JNI_TRUE},
    JNIEnv,
};
use my_remote_media::tile_codec::DecodedBgraTile;
use my_remote_proto::{ColorMode, ControlMsg, StreamQuality, VirtualDisplayAction};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    thread,
};
use tokio::sync::{mpsc, oneshot};

struct Connection {
    stop: oneshot::Sender<&'static str>,
    commands: mpsc::Sender<SessionCommand>,
}

static SESSIONS: LazyLock<Mutex<HashMap<jlong, Connection>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn stop(id: jlong, reason: &'static str) {
    if let Some(session) = SESSIONS.lock().unwrap().remove(&id) {
        let _ = session.stop.send(reason);
    }
}

fn send_cmd(id: jlong, cmd: SessionCommand, drop_on_full: bool) {
    let full = SESSIONS.lock().unwrap().get(&id).is_some_and(|session| {
        matches!(
            session.commands.try_send(cmd),
            Err(mpsc::error::TrySendError::Full(_))
        )
    });
    if full && !drop_on_full {
        // Closing the connection makes the host release held input immediately.
        stop(id, "输入等待超时，连接已结束");
    }
}

struct AndroidListener<'env, 'local> {
    id: jlong,
    env: &'env mut JNIEnv<'local>,
    receiver: GlobalRef,
}

impl Listener for AndroidListener<'_, '_> {
    fn status(&mut self, event: i32, message: &str) -> Result<()> {
        self.env.with_local_frame(4, |env| -> Result<()> {
            let text = env.new_string(message)?;
            env.call_method(
                self.receiver.as_obj(),
                "onStatus",
                "(JILjava/lang/String;)V",
                &[
                    JValue::Long(self.id),
                    JValue::Int(event as jint),
                    JValue::Object(text.as_ref()),
                ],
            )?;
            Ok(())
        })
    }

    fn frame(
        &mut self,
        display_id: u32,
        width: u32,
        height: u32,
        tiles: &[DecodedBgraTile],
    ) -> Result<()> {
        let mut regions = Vec::with_capacity(4 * tiles.len());
        let mut colors = Vec::with_capacity(tiles.iter().map(|tile| tile.bgra.len() / 4).sum());
        for tile in tiles {
            let r = tile.rect;
            regions.extend([r.x as jint, r.y as jint, r.width as jint, r.height as jint]);
            colors.extend(
                tile.bgra
                    .chunks_exact(4)
                    .map(|bgra| i32::from_le_bytes([bgra[0], bgra[1], bgra[2], 255])),
            );
        }
        self.env.with_local_frame(4, |env| -> Result<()> {
            let coordinates = env.new_int_array(regions.len() as jint)?;
            env.set_int_array_region(&coordinates, 0, &regions)?;
            let pixels = env.new_int_array(colors.len() as jint)?;
            env.set_int_array_region(&pixels, 0, &colors)?;
            env.call_method(
                self.receiver.as_obj(),
                "onFrame",
                "(JIII[I[I)V",
                &[
                    JValue::Long(self.id),
                    JValue::Int(display_id as jint),
                    JValue::Int(width as jint),
                    JValue::Int(height as jint),
                    JValue::Object(coordinates.as_ref()),
                    JValue::Object(pixels.as_ref()),
                ],
            )?;
            Ok(())
        })
    }

    fn h264_frame(
        &mut self,
        display_id: u32,
        screen_w: u32,
        screen_h: u32,
        enc_w: u32,
        enc_h: u32,
        annex_b: &[u8],
        is_keyframe: bool,
        dirty_rects: &[i32],
    ) -> Result<()> {
        self.env.with_local_frame(6, |env| -> Result<()> {
            let bytes = env.byte_array_from_slice(annex_b)?;
            let dirty = env.new_int_array(dirty_rects.len() as jint)?;
            if !dirty_rects.is_empty() {
                env.set_int_array_region(&dirty, 0, dirty_rects)?;
            }
            env.call_method(
                self.receiver.as_obj(),
                "onH264Frame",
                "(JIIIII[BZ[I)V",
                &[
                    JValue::Long(self.id),
                    JValue::Int(display_id as jint),
                    JValue::Int(screen_w as jint),
                    JValue::Int(screen_h as jint),
                    JValue::Int(enc_w as jint),
                    JValue::Int(enc_h as jint),
                    JValue::Object(bytes.as_ref()),
                    JValue::Bool(if is_keyframe { JNI_TRUE } else { JNI_FALSE }),
                    JValue::Object(dirty.as_ref()),
                ],
            )?;
            Ok(())
        })
    }

    fn control_event(&mut self, kind: &str, json: &str) -> Result<()> {
        self.env.with_local_frame(4, |env| -> Result<()> {
            let kind_str = env.new_string(kind)?;
            let json_str = env.new_string(json)?;
            env.call_method(
                self.receiver.as_obj(),
                "onControlEvent",
                "(JLjava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Long(self.id),
                    JValue::Object(kind_str.as_ref()),
                    JValue::Object(json_str.as_ref()),
                ],
            )?;
            Ok(())
        })
    }
}

fn spawn_session_thread(env: &mut JNIEnv, receiver: JObject, id: jlong, target: Target) -> Result<()> {
    let vm = env.get_java_vm()?;
    let receiver = env.new_global_ref(receiver)?;
    let (commands, inbox) = mpsc::channel(256);
    let (stop_tx, stop_rx) = oneshot::channel();
    SESSIONS.lock().unwrap().insert(
        id,
        Connection {
            stop: stop_tx,
            commands,
        },
    );

    let worker = thread::Builder::new()
        .name("lucidesk-session".into())
        .spawn(move || {
            if let Ok(mut attached) = vm.attach_current_thread() {
                let mut listener = AndroidListener {
                    id,
                    env: &mut attached,
                    receiver,
                };
                let result = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            tokio::select! {
                                reason = stop_rx => match reason.unwrap_or("") {
                                    "" => Ok(()),
                                    reason => Err(anyhow!(reason)),
                                },
                                result = session::run(target, inbox, &mut listener) => result,
                            }
                        })
                    });
                SESSIONS.lock().unwrap().remove(&id);
                if listener.env.exception_check().unwrap_or(false) {
                    let _ = listener.env.exception_clear();
                }
                let message = result
                    .err()
                    .map(|error| format!("{error:#}"))
                    .unwrap_or_default();
                let _ = listener.status(STATUS_CLOSED, &message);
            } else {
                SESSIONS.lock().unwrap().remove(&id);
            }
        });
    if let Err(error) = worker {
        stop(id, "");
        return Err(error.into());
    }
    Ok(())
}

fn parse_color_mode(code: jint) -> ColorMode {
    match code {
        0 => ColorMode::Yuv420,
        2 => ColorMode::Yuv444,
        _ => ColorMode::BuildToLossless444,
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeStart(
    mut env: JNIEnv,
    receiver: JObject,
    id: jlong,
    relay: jboolean,
    address: JString,
    credential: JString,
) {
    let result = (|| -> Result<()> {
        let address: String = env.get_string(&address)?.into();
        let credential: String = env.get_string(&credential)?.into();
        let target = Target::parse_legacy(relay != JNI_FALSE, &address, &credential)?;
        spawn_session_thread(&mut env, receiver, id, target)
    })();
    if let Err(error) = result {
        if !env.exception_check().unwrap_or(true) {
            let _ = env.throw_new("java/lang/IllegalArgumentException", format!("{error:#}"));
        }
    }
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeStartMesh(
    mut env: JNIEnv,
    receiver: JObject,
    id: jlong,
    address: JString,
    network_name: JString,
    network_secret: JString,
    access_password: JString,
    expected_fingerprint: JString,
    use_mesh_forward: jboolean,
    color_mode: jint,
) {
    let result = (|| -> Result<()> {
        let address: String = env.get_string(&address)?.into();
        let network_name: String = env.get_string(&network_name)?.into();
        let network_secret: String = env.get_string(&network_secret)?.into();
        let access_password: String = env.get_string(&access_password)?.into();
        let expected_fingerprint: String = env.get_string(&expected_fingerprint)?.into();
        let target = Target::parse_mesh(
            &address,
            &network_name,
            &network_secret,
            &access_password,
            &expected_fingerprint,
            use_mesh_forward != JNI_FALSE,
            parse_color_mode(color_mode),
        )?;
        spawn_session_thread(&mut env, receiver, id, target)
    })();
    if let Err(error) = result {
        if !env.exception_check().unwrap_or(true) {
            let _ = env.throw_new("java/lang/IllegalArgumentException", format!("{error:#}"));
        }
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeStop(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    stop(id, "");
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativePointer(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    display_id: jint,
    x: jint,
    y: jint,
    action: jint,
    wheel: jint,
) {
    let events = input::pointer(display_id.max(1) as u32, x, y, action, wheel);
    if !events.is_empty() {
        send_cmd(id, SessionCommand::Input(events), action == 0);
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeKey(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    key: JString,
    modifiers: jint,
) {
    if let Ok(key) = env.get_string(&key) {
        let events = input::shortcut(&String::from(key), modifiers);
        if !events.is_empty() {
            send_cmd(id, SessionCommand::Input(events), false);
        }
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeType(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    text: JString,
) {
    if let Ok(text) = env.get_string(&text) {
        let events = input::text(&String::from(text));
        if !events.is_empty() {
            send_cmd(id, SessionCommand::Input(events), false);
        }
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSetColorMode(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    color_mode: jint,
) {
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::SetColorMode(parse_color_mode(color_mode))),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSetStreamQuality(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    display_id: jint,
    bitrate_mbps: jint,
    max_fps: jint,
) {
    let quality = StreamQuality {
        bitrate_mbps: bitrate_mbps.clamp(4, 30) as u8,
        max_fps: max_fps.clamp(15, 60) as u8,
    };
    if quality.is_supported() {
        send_cmd(
            id,
            SessionCommand::Control(ControlMsg::SetStreamQuality {
                display_id: display_id.max(1) as u32,
                quality,
            }),
            true,
        );
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSwitchMonitor(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    display_id: jint,
) {
    send_cmd(
        id,
        SessionCommand::SwitchMonitor(display_id.max(1) as u32),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSetPrivacy(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    curtain: jint,
    auto_lock: jint,
) {
    let opt = |v: jint| match v {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::SetPrivacyConfig {
            privacy_curtain: opt(curtain),
            auto_lock_on_disconnect: opt(auto_lock),
        }),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeLockAndDisconnect(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::EndSessionAndLockNow),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSendCad(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::SendSecureAttentionSequence),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSetDisplayConfig(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    width: jint,
    height: jint,
    scale_percent: jint,
    restore_on_disconnect: jint,
) {
    let opt_u32 = |v: jint| (v > 0).then_some(v as u32);
    let opt_bool = |v: jint| match v {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::SetDisplayConfig {
            width: opt_u32(width),
            height: opt_u32(height),
            scale_percent: opt_u32(scale_percent),
            restore_on_disconnect: opt_bool(restore_on_disconnect),
            drag_wireframe: None,
        }),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeRestoreDisplay(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::RestoreOriginalDisplay),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeVirtualDisplay(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    action: jint,
    width: jint,
    height: jint,
) {
    let w = (width > 0).then_some(width as u32);
    let h = (height > 0).then_some(height as u32);
    let cmd = match action {
        0 => VirtualDisplayAction::DisableAll,
        1 => VirtualDisplayAction::EnableExclusive {
            width: w,
            height: h,
        },
        2 => VirtualDisplayAction::AddExtendedDisplayWithSize {
            width: w,
            height: h,
        },
        3 => VirtualDisplayAction::RemoveLastExtendedDisplay,
        4 => VirtualDisplayAction::InstallDriver,
        _ => return,
    };
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::VirtualDisplayCommand(cmd)),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeSetClipboard(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    text: JString,
) {
    if let Ok(text) = env.get_string(&text) {
        send_cmd(
            id,
            SessionCommand::Control(ControlMsg::ClipboardText(String::from(text))),
            true,
        );
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeRequestKeyFrame(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    send_cmd(
        id,
        SessionCommand::Control(ControlMsg::RequestKeyFrame),
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeFileList(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    req_id: jlong,
    path: JString,
) {
    let path_opt = if path.is_null() {
        None
    } else {
        env.get_string(&path)
            .ok()
            .map(String::from)
            .filter(|s| !s.trim().is_empty())
    };
    send_cmd(
        id,
        SessionCommand::FileList {
            req_id: req_id.max(0) as u64,
            path: path_opt,
        },
        true,
    );
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeFileCreateDir(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    req_id: jlong,
    directory: JString,
    name: JString,
) {
    if let (Ok(directory), Ok(name)) = (env.get_string(&directory), env.get_string(&name)) {
        send_cmd(
            id,
            SessionCommand::FileCreateDir {
                req_id: req_id.max(0) as u64,
                directory: String::from(directory),
                name: String::from(name),
            },
            true,
        );
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeFileDownload(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    req_id: jlong,
    remote_dir: JString,
    name: JString,
    local_path: JString,
) {
    if let (Ok(remote_dir), Ok(name), Ok(local_path)) = (
        env.get_string(&remote_dir),
        env.get_string(&name),
        env.get_string(&local_path),
    ) {
        send_cmd(
            id,
            SessionCommand::FileDownload {
                req_id: req_id.max(0) as u64,
                remote_dir: String::from(remote_dir),
                name: String::from(name),
                local_path: String::from(local_path),
            },
            true,
        );
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeFileUpload(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    req_id: jlong,
    local_path: JString,
    remote_dir: JString,
    name: JString,
) {
    if let (Ok(local_path), Ok(remote_dir), Ok(name)) = (
        env.get_string(&local_path),
        env.get_string(&remote_dir),
        env.get_string(&name),
    ) {
        send_cmd(
            id,
            SessionCommand::FileUpload {
                req_id: req_id.max(0) as u64,
                local_path: String::from(local_path),
                remote_dir: String::from(remote_dir),
                name: String::from(name),
            },
            true,
        );
    }
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeYuv420ToArgb(
    env: JNIEnv,
    _: JClass,
    y_buf: JByteBuffer,
    y_row_stride: jint,
    u_buf: JByteBuffer,
    v_buf: JByteBuffer,
    uv_row_stride: jint,
    uv_pixel_stride: jint,
    src_w: jint,
    src_h: jint,
    dst_w: jint,
    dst_h: jint,
    dirty_rects: JIntArray,
    out_argb: JIntArray,
) -> jboolean {
    let ok = (|| -> Result<bool> {
        let y_ptr = env.get_direct_buffer_address(&y_buf)?;
        let y_len = env.get_direct_buffer_capacity(&y_buf)?;
        let u_ptr = env.get_direct_buffer_address(&u_buf)?;
        let u_len = env.get_direct_buffer_capacity(&u_buf)?;
        let v_ptr = env.get_direct_buffer_address(&v_buf)?;
        let v_len = env.get_direct_buffer_capacity(&v_buf)?;

        let dirty_len = if dirty_rects.is_null() {
            0
        } else {
            env.get_array_length(&dirty_rects)? as usize
        };
        let mut dirty = vec![0i32; dirty_len];
        if dirty_len > 0 {
            env.get_int_array_region(&dirty_rects, 0, &mut dirty)?;
        }

        let out_len = env.get_array_length(&out_argb)? as usize;
        let mut out = vec![0i32; out_len];
        if dirty_len > 0 {
            env.get_int_array_region(&out_argb, 0, &mut out)?;
        }

        let y_slice = unsafe { std::slice::from_raw_parts(y_ptr, y_len) };
        let u_slice = unsafe { std::slice::from_raw_parts(u_ptr, u_len) };
        let v_slice = unsafe { std::slice::from_raw_parts(v_ptr, v_len) };

        let converted = yuv::blit_yuv420_to_argb(
            y_slice,
            y_row_stride.max(0) as usize,
            u_slice,
            v_slice,
            uv_row_stride.max(0) as usize,
            uv_pixel_stride.max(0) as usize,
            src_w.max(0) as usize,
            src_h.max(0) as usize,
            dst_w.max(0) as usize,
            dst_h.max(0) as usize,
            &dirty,
            &mut out,
        );
        if converted {
            env.set_int_array_region(&out_argb, 0, &out)?;
        }
        Ok(converted)
    })()
    .unwrap_or(false);

    if ok {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// ───────────────────────────── Private P2P Mesh JNI (`NativeMesh`) ─────────────────────────────

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeMesh_nativeStart(
    mut env: JNIEnv,
    _: JClass,
    network_name: JString,
    network_secret: JString,
    hostname: JString,
    peers_csv: JString,
    virtual_ipv4: JString,
    lazy_p2p: jboolean,
) -> jboolean {
    let result = (|| -> Result<()> {
        let network_name: String = env.get_string(&network_name)?.into();
        let network_secret: String = env.get_string(&network_secret)?.into();
        let hostname: String = env.get_string(&hostname)?.into();
        let peers_csv: String = env.get_string(&peers_csv)?.into();
        let virtual_ipv4: String = env.get_string(&virtual_ipv4)?.into();
        let bootstrap_peers = peers_csv
            .split([',', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        mesh::start_mesh(mesh::MeshConfig {
            network_name,
            network_secret,
            hostname,
            bootstrap_peers,
            virtual_ipv4: (!virtual_ipv4.trim().is_empty()).then_some(virtual_ipv4),
            lazy_p2p: lazy_p2p != JNI_FALSE,
        })
    })();
    if let Err(error) = result {
        if !env.exception_check().unwrap_or(true) {
            let _ = env.throw_new("java/lang/IllegalStateException", format!("{error:#}"));
        }
        return JNI_FALSE;
    }
    JNI_TRUE
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeMesh_nativeStop(_: JNIEnv, _: JClass) {
    mesh::stop_mesh();
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeMesh_nativeSnapshotJson<'local>(
    env: JNIEnv<'local>,
    _: JClass<'local>,
) -> JString<'local> {
    let json = mesh::snapshot_json();
    env.new_string(json)
        .unwrap_or_else(|_| JString::default())
}
