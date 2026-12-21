use crate::{
    input,
    session::{self, Listener, Target},
};
use anyhow::{anyhow, Result};
use jni::{
    objects::{GlobalRef, JClass, JObject, JString, JValue},
    sys::{jboolean, jint, jlong, JNI_FALSE},
    JNIEnv,
};
use my_remote_media::tile_codec::DecodedBgraTile;
use my_remote_proto::{HostWelcome, InputEvent, SessionMode};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    thread,
};
use tokio::sync::{mpsc, oneshot};

struct Connection {
    stop: oneshot::Sender<&'static str>,
    commands: mpsc::Sender<Vec<InputEvent>>,
}

static SESSIONS: LazyLock<Mutex<HashMap<jlong, Connection>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn stop(id: jlong, reason: &'static str) {
    if let Some(session) = SESSIONS.lock().unwrap().remove(&id) {
        let _ = session.stop.send(reason);
    }
}

fn send(id: jlong, events: Vec<InputEvent>) {
    if events.is_empty() {
        return;
    }
    let full = SESSIONS.lock().unwrap().get(&id).is_some_and(|session| {
        matches!(
            session.commands.try_send(events),
            Err(mpsc::error::TrySendError::Full(_))
        )
    });
    if full {
        // Closing the connection makes the host release held input immediately.
        stop(id, "输入等待超时，连接已结束");
    }
}

struct AndroidListener<'env, 'local> {
    id: jlong,
    env: &'env mut JNIEnv<'local>,
    receiver: GlobalRef,
}

impl AndroidListener<'_, '_> {
    fn status(&mut self, event: jint, message: &str) -> Result<()> {
        self.env.with_local_frame(4, |env| -> Result<()> {
            let text = env.new_string(message)?;
            env.call_method(
                self.receiver.as_obj(),
                "onStatus",
                "(JILjava/lang/String;)V",
                &[
                    JValue::Long(self.id),
                    JValue::Int(event),
                    JValue::Object(text.as_ref()),
                ],
            )?;
            Ok(())
        })
    }
}

impl Listener for AndroidListener<'_, '_> {
    fn waiting_for_approval(&mut self) -> Result<()> {
        self.status(0, "等待电脑端确认")
    }

    fn transport(&mut self, message: &str) -> Result<()> {
        self.status(0, message)
    }

    fn save_binding(&mut self, saved: &my_remote_proto::mobile::SavedDesktop) -> Result<()> {
        let serialized = serde_json::to_string(saved)?;
        self.env.with_local_frame(4, |env| -> Result<()> {
            let text = env.new_string(&serialized)?;
            let fingerprint = env.new_string(&saved.desktop.fingerprint)?;
            let stored = env.call_method(
                self.receiver.as_obj(),
                "onBound",
                "(Ljava/lang/String;Ljava/lang/String;)Z",
                &[
                    JValue::Object(fingerprint.as_ref()),
                    JValue::Object(text.as_ref()),
                ],
            )?.z()?;
            anyhow::ensure!(stored, "手机无法保存绑定，请重新扫码");
            Ok(())
        })
    }

    fn connected(&mut self, host: &HostWelcome) -> Result<()> {
        self.status(1, &host.host_name)
    }

    fn frame(&mut self, width: u32, height: u32, tiles: &[DecodedBgraTile]) -> Result<()> {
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
                "(JII[I[I)V",
                &[
                    JValue::Long(self.id),
                    JValue::Int(width as jint),
                    JValue::Int(height as jint),
                    JValue::Object(coordinates.as_ref()),
                    JValue::Object(pixels.as_ref()),
                ],
            )?;
            Ok(())
        })
    }
}

#[no_mangle]
extern "system" fn Java_io_github_l1ear_lucidesk_NativeSession_nativeStart(
    mut env: JNIEnv,
    receiver: JObject,
    id: jlong,
    mode: jint,
    address: JString,
    credential: JString,
    extended_display: jboolean,
    display_width: jint,
    display_height: jint,
    dpi_scale: jint,
) {
    let result = (|| -> Result<()> {
        let address: String = env.get_string(&address)?.into();
        let credential: String = env.get_string(&credential)?.into();
        let target = Target::parse_mode(mode, &address, &credential)?;
        let session_mode = if extended_display != JNI_FALSE && mode == 0 {
            let w = u32::try_from(display_width).unwrap_or(1920).clamp(640, 3840) & !1;
            let h = u32::try_from(display_height).unwrap_or(1080).clamp(480, 2160) & !1;
            let dpi = u16::try_from(dpi_scale).unwrap_or(125).clamp(100, 300);
            SessionMode::ExtendedDisplay {
                width: w.max(640),
                height: h.max(480),
                dpi_scale: dpi,
            }
        } else {
            SessionMode::Desktop
        };
        let vm = env.get_java_vm()?;
        let receiver = env.new_global_ref(receiver)?;
        let (commands, inbox) = mpsc::channel(128);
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
                    // The Java callbacks and Tokio runtime stay on this thread.
                    let mut listener = AndroidListener {
                        id,
                        env: &mut attached,
                        receiver,
                    };
                    let result = tokio::runtime::Builder::new_current_thread()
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
                                    result = session::run(target, session_mode, inbox, &mut listener) => result,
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
                    let _ = listener.status(2, &message);
                } else {
                    SESSIONS.lock().unwrap().remove(&id);
                }
            });
        if let Err(error) = worker {
            stop(id, "");
            return Err(error.into());
        }
        Ok(())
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
    x: jint,
    y: jint,
    action: jint,
    wheel: jint,
) {
    send(id, input::pointer(x, y, action, wheel));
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
        send(id, input::shortcut(&String::from(key), modifiers));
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
        send(id, input::text(&String::from(text)));
    }
}
