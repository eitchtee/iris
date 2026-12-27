//! The functions that Kotlin calls, and the thread that calls Kotlin. There is one session at a time.

use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use iris_proto::auth::DeviceIdentity;
use iris_proto::frame::BinaryFrame;
use iris_proto::hid::HidUsage;
use iris_proto::protocol::{InputEvent, MouseButton, VideoCodec};
use jni::errors::Error as JniError;
use jni::objects::{GlobalRef, JByteArray, JObject, JString, JValue};
use jni::sys::{jboolean, jfloat, jint, jstring};
use jni::{JNIEnv, JavaVM};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

use crate::client::{normalize_address, ClientCommand, ClientEvent, IrisClient};
use crate::clipboard::ClipboardGuard;
use crate::files::{self, FileSession};
use crate::gamepad;
use crate::identity;
use crate::messages::{parse_control, Event, Request, SessionConfig, SessionState};

/// Enough for a short hiccup of the thread that hands frames over. Longer ones slow the host down.
const EVENT_QUEUE: usize = 32;
/// The first byte of sound in PCM, the only format that hosts send.
const AUDIO_PCM: u8 = 0x01;

static IDENTITY: OnceLock<DeviceIdentity> = OnceLock::new();
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

struct Session {
    client: IrisClient,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// Of the last frame that Kotlin got, for the host to tell what the pointer was on.
    display_gen: AtomicU32,
    clipboard: Mutex<ClipboardGuard>,
    /// `None` while there is no connection.
    files: watch::Sender<Option<FileSession>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn runtime() -> Result<&'static Runtime, String> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    let start = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("iris-net")
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
    };
    RUNTIME.get_or_init(start).as_ref().map_err(Clone::clone)
}

/// Nothing happens without a session.
fn send(command: ClientCommand) {
    if let Some(session) = &*lock(&SESSION) {
        session.client.send(command);
    }
}

fn input(event: InputEvent) {
    send(ClientCommand::SendInput(event));
}

fn mouse_button(button: jint) -> Option<MouseButton> {
    Some(match button {
        1 => MouseButton::Left,
        2 => MouseButton::Right,
        3 => MouseButton::Middle,
        4 => MouseButton::Back,
        5 => MouseButton::Forward,
        _ => return None,
    })
}

fn codec_number(codec: VideoCodec) -> jint {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::Av1 => 2,
    }
}

fn string(env: &mut JNIEnv, value: &JString) -> Result<String, String> {
    let value = env.get_string(value).map_err(|error| error.to_string())?;
    Ok(value.into())
}

/// Throws an `IllegalStateException` for a failure.
fn or_throw<T>(env: &mut JNIEnv, result: Result<T, String>) -> Option<T> {
    result
        .map_err(|message| {
            // Fails only if an exception is on its way already.
            let _ = env.throw_new("java/lang/IllegalStateException", message);
        })
        .ok()
}

fn new_string(env: &mut JNIEnv, value: Result<String, String>) -> jstring {
    let value = value.and_then(|value| env.new_string(value).map_err(|e| e.to_string()));
    or_throw(env, value).map_or(std::ptr::null_mut(), JString::into_raw)
}

fn init_identity(dir: &str) -> Result<String, String> {
    let identity = match IDENTITY.get() {
        Some(identity) => identity,
        None => {
            let loaded = identity::load_or_create(Path::new(dir)).map_err(|e| e.to_string())?;
            IDENTITY.get_or_init(|| loaded)
        }
    };
    Ok(identity.device_id().to_string())
}

fn connect(env: &mut JNIEnv, config: &JString, callback: &JObject) -> Result<(), String> {
    let config: SessionConfig =
        serde_json::from_str(&string(env, config)?).map_err(|error| error.to_string())?;
    let identity = IDENTITY.get().ok_or("initIdentity comes first")?;
    let options = config.options(identity.clone())?;
    let vm = env.get_java_vm().map_err(|error| error.to_string())?;
    let callback = env
        .new_global_ref(callback)
        .map_err(|error| error.to_string())?;

    let (sender, events) = mpsc::channel(EVENT_QUEUE);
    let shared = Arc::<Shared>::default();
    let handed = shared.clone();
    let runtime = runtime()?;
    std::thread::Builder::new()
        .name("iris-events".into())
        .spawn(move || pump(&vm, &callback, events, &handed))
        .map_err(|error| error.to_string())?;
    // Ends the session before, whose callback hears of it.
    *lock(&SESSION) = Some(Session {
        client: IrisClient::connect(runtime.handle(), options, sender),
        shared,
    });
    Ok(())
}

/// Hands everything over in order until the session has ended.
fn pump(
    vm: &JavaVM,
    callback: &GlobalRef,
    mut events: mpsc::Receiver<ClientEvent>,
    shared: &Shared,
) {
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let mut state = SessionState::default();
    while let Some(event) = events.blocking_recv() {
        // This thread never returns to Java, which would free the objects made here.
        let handed =
            env.with_local_frame(8, |env| hand_over(env, callback, event, &mut state, shared));
        if handed.is_err() {
            // An exception in Kotlin costs one event, not the session.
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
    }
}

fn hand_over(
    env: &mut JNIEnv,
    callback: &GlobalRef,
    event: ClientEvent,
    state: &mut SessionState,
    shared: &Shared,
) -> Result<(), JniError> {
    match &event {
        ClientEvent::Connected(host) => {
            shared.files.send_replace(FileSession::new(host));
        }
        ClientEvent::Reconnecting { .. } | ClientEvent::Disconnected(_) => {
            shared.files.send_replace(None);
        }
        _ => {}
    }
    let event = match event {
        ClientEvent::VideoFrame(BinaryFrame::Video {
            keyframe,
            codec,
            timestamp_us,
            display_gen,
            data,
        }) => {
            shared.display_gen.store(display_gen, Ordering::Relaxed);
            let data = env.byte_array_from_slice(&data)?;
            let arguments = [
                JValue::Int(codec_number(codec)),
                JValue::Bool(keyframe.into()),
                JValue::Long(timestamp_us as i64),
                JValue::Int(display_gen as jint),
                JValue::Object(&data),
            ];
            env.call_method(callback, "onVideoFrame", "(IZJI[B)V", &arguments)?;
            return Ok(());
        }
        ClientEvent::AudioPacket { timestamp_us, data } => {
            if let Some((&AUDIO_PCM, pcm)) = data.split_first() {
                let pcm = env.byte_array_from_slice(pcm)?;
                let arguments = [JValue::Long(timestamp_us as i64), JValue::Object(&pcm)];
                env.call_method(callback, "onAudioFrame", "(J[B)V", &arguments)?;
            }
            return Ok(());
        }
        ClientEvent::CameraFrame { index, jpeg } => {
            let jpeg = env.byte_array_from_slice(&jpeg)?;
            let arguments = [JValue::Int(index.into()), JValue::Object(&jpeg)];
            env.call_method(callback, "onCameraFrame", "(I[B)V", &arguments)?;
            return Ok(());
        }
        ClientEvent::HostMic(pcm) => {
            let pcm = env.byte_array_from_slice(&pcm)?;
            env.call_method(callback, "onHostMic", "([B)V", &[JValue::Object(&pcm)])?;
            return Ok(());
        }
        ClientEvent::ClipboardUpdate(update) => {
            let content = lock(&shared.clipboard).remote(update);
            content.map(Event::clipboard)
        }
        event => state.event(event),
    };
    if let Some(event) = event {
        let json = env.new_string(event.to_json())?;
        let arguments = [JValue::Object(&json)];
        env.call_method(callback, "onEvent", "(Ljava/lang/String;)V", &arguments)?;
    }
    Ok(())
}

fn control(json: &str) -> Result<(), String> {
    let request = parse_control(json)?;
    if let Some(session) = &*lock(&SESSION) {
        match request {
            Request::Command(command) => session.client.send(command),
            Request::Clipboard(content) => {
                let update = lock(&session.shared.clipboard).local(content);
                if let Some(update) = update {
                    session.client.send(ClientCommand::SendClipboard(update));
                }
            }
        }
    }
    Ok(())
}

fn transfer(
    env: &mut JNIEnv,
    remote: &JString,
    local: &JString,
    run: impl FnOnce(String, String) -> String,
) -> Result<String, String> {
    Ok(run(string(env, remote)?, string(env, local)?))
}

/// Blocks until the request is through or its connection is gone.
fn file_request<F>(request: impl FnOnce(FileSession) -> F) -> String
where
    F: Future<Output = Result<String, String>>,
{
    let connection = lock(&SESSION).as_ref().map(|s| s.shared.files.subscribe());
    let result = match (connection, runtime()) {
        (Some(connection), Ok(runtime)) => {
            runtime.block_on(files::while_connected(connection, request))
        }
        (None, _) => Err(files::NOT_CONNECTED.into()),
        (_, Err(error)) => Err(error),
    };
    result.unwrap_or_else(|error| serde_json::json!({ "error": error }).to_string())
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_initIdentity(
    mut env: JNIEnv,
    _: JObject,
    data_dir: JString,
) -> jstring {
    let id = string(&mut env, &data_dir).and_then(|dir| init_identity(&dir));
    new_string(&mut env, id)
}

/// `null` for what is not an address.
#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_normalizeAddress(
    mut env: JNIEnv,
    _: JObject,
    address: JString,
) -> jstring {
    let normalized = string(&mut env, &address).map(|address| normalize_address(&address).ok());
    match or_throw(&mut env, normalized).flatten() {
        Some(address) => new_string(&mut env, Ok(address)),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_connectSession(
    mut env: JNIEnv,
    _: JObject,
    config: JString,
    callback: JObject,
) {
    let result = connect(&mut env, &config, &callback);
    or_throw(&mut env, result);
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_disconnectSession(_: JNIEnv, _: JObject) {
    if let Some(session) = lock(&SESSION).take() {
        session.client.send(ClientCommand::Disconnect);
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendMouseMove(
    _: JNIEnv,
    _: JObject,
    x: jfloat,
    y: jfloat,
) {
    if let Some(session) = &*lock(&SESSION) {
        let display_gen = session.shared.display_gen.load(Ordering::Relaxed);
        let event = InputEvent::MouseMoveAbs { x, y, display_gen };
        session.client.send(ClientCommand::SendInput(event));
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendMouseButton(
    _: JNIEnv,
    _: JObject,
    button: jint,
    down: jboolean,
) {
    if let Some(button) = mouse_button(button) {
        input(InputEvent::MouseButton {
            button,
            down: down != 0,
        });
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendMouseScroll(
    _: JNIEnv,
    _: JObject,
    dx: jfloat,
    dy: jfloat,
) {
    input(InputEvent::MouseScroll { dx, dy });
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendMouseRelative(
    _: JNIEnv,
    _: JObject,
    dx: jint,
    dy: jint,
) {
    send(ClientCommand::SendRawMouse { dx, dy });
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendKey(
    _: JNIEnv,
    _: JObject,
    keysym: jint,
    down: jboolean,
) {
    input(InputEvent::KeySym {
        keysym: keysym as u32,
        down: down != 0,
    });
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendRawKey(
    _: JNIEnv,
    _: JObject,
    hid_usage: jint,
    down: jboolean,
) {
    if let Ok(usage) = u16::try_from(hid_usage) {
        send(ClientCommand::SendRawKey {
            hid_usage: HidUsage(usage),
            down: down != 0,
        });
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendGamepad(
    _: JNIEnv,
    _: JObject,
    index: jint,
    buttons: jint,
    left_trigger: jint,
    right_trigger: jint,
    lx: jint,
    ly: jint,
    rx: jint,
    ry: jint,
) {
    let triggers = [left_trigger, right_trigger];
    if let Some(command) = gamepad::command(index, buttons, triggers, [lx, ly, rx, ry]) {
        send(command);
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendMic(
    env: JNIEnv,
    _: JObject,
    pcm: JByteArray,
) {
    // Fails only if an exception is on its way already.
    if let Ok(pcm) = env.convert_byte_array(&pcm) {
        send(ClientCommand::SendMic(pcm.into()));
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendText(
    mut env: JNIEnv,
    _: JObject,
    text: JString,
) {
    let text = string(&mut env, &text);
    if let Some(text) = or_throw(&mut env, text) {
        input(InputEvent::TextInput { text });
    }
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_releaseAllKeys(_: JNIEnv, _: JObject) {
    input(InputEvent::ReleaseAllKeys);
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_sendControl(
    mut env: JNIEnv,
    _: JObject,
    command: JString,
) {
    let result = string(&mut env, &command).and_then(|json| control(&json));
    or_throw(&mut env, result);
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_listFiles(
    mut env: JNIEnv,
    _: JObject,
    path: JString,
) -> jstring {
    let answer = string(&mut env, &path)
        .map(|path| file_request(|session| async move { files::list(&session, &path).await }));
    new_string(&mut env, answer)
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_downloadFile(
    mut env: JNIEnv,
    _: JObject,
    remote_path: JString,
    local_path: JString,
) -> jstring {
    let answer = transfer(&mut env, &remote_path, &local_path, |remote, local| {
        file_request(|session| async move {
            files::download(&session, &remote, Path::new(&local)).await?;
            Ok("ok".into())
        })
    });
    new_string(&mut env, answer)
}

#[no_mangle]
extern "system" fn Java_com_iris_android_core_IrisCore_uploadFile(
    mut env: JNIEnv,
    _: JObject,
    local_path: JString,
    remote_path: JString,
) -> jstring {
    let answer = transfer(&mut env, &remote_path, &local_path, |remote, local| {
        file_request(|session| async move {
            files::upload(&session, Path::new(&local), &remote).await?;
            Ok("ok".into())
        })
    });
    new_string(&mut env, answer)
}
