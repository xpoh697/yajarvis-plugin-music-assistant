//! Sendspin WebSocket player (`player@v1`) and PCM output via YaJarvis `music.pcm` -> `aplay`.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_tungstenite::tungstenite::Message;

use crate::ma::normalize_ma_url;

/// Maximum raw PCM bytes per `music.pcm` call: 23040 bytes -> 30720 base64 chars.
/// Divisible by 3 (exact base64 length) and by 4 (stereo 16-bit frame alignment).
pub const MAX_PCM_CHUNK_RAW: usize = 23_040;
/// Hard limit enforced by the YaJarvis core for `music.pcm` base64 payload.
pub const MAX_PCM_BASE64_CHARS: usize = 30_720;
/// Header size for pre-spec-177 / unencrypted Sendspin audio chunk:
/// 1 byte message type (`4`) + 8 bytes big-endian timestamp_us.
pub const AUDIO_CHUNK_HEADER_LEN: usize = 9;

const SAMPLE_RATE_HZ: u32 = 48_000;
const CHANNELS: u16 = 2;
const BIT_DEPTH: u16 = 16;
const BUFFER_CAPACITY: u64 = 192_000;
const DEFAULT_PATH: &str = "/opt/sbin:/opt/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const TIME_SYNC_INTERVAL: Duration = Duration::from_secs(10);

/// Callback trait for core RPC (`music.pcm`, `music.state`), mockable in unit tests.
pub trait HostSink: Send + Sync + 'static {
    fn call(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioSinkMode {
    Aplay(String),
    Null,
}

/// Derives Sendspin WebSocket URL from explicit override or `ma_url`.
pub fn derive_sendspin_url(ma_url: &str, override_url: &str) -> Result<String, String> {
    let over = override_url.trim();
    if !over.is_empty() {
        return validate_ws_url(over);
    }
    let ma = normalize_ma_url(ma_url).map_err(|e| e.message_ru())?;
    let (ws_scheme, rest) = if let Some(r) = ma.strip_prefix("https://") {
        ("wss", r)
    } else if let Some(r) = ma.strip_prefix("http://") {
        ("ws", r)
    } else {
        return Err("Некорректный адрес Music Assistant для Sendspin.".into());
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("Некорректный адрес Music Assistant для Sendspin.".into());
    }
    Ok(format!("{ws_scheme}://{authority}/sendspin"))
}

/// Strips query, fragment, and userinfo before logging a WebSocket URL.
pub(crate) fn redact_ws_url(raw: &str) -> String {
    let Ok(mut u) = reqwest::Url::parse(raw) else {
        return "<invalid-url>".into();
    };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.set_fragment(None);
    u.to_string()
}

/// For plain `ws://<host>:<port>/sendspin` URLs on a non-8927 port (e.g. `:8095`),
/// returns `ws://<host>:8927/sendspin` as an automatic fallback for direct LAN setups without a reverse proxy.
pub(crate) fn fallback_sendspin_url(primary_ws: &str) -> Option<String> {
    let mut u = reqwest::Url::parse(primary_ws).ok()?;
    if u.scheme() != "ws" {
        return None;
    }
    if u.port() == Some(8927) {
        return None;
    }
    if !u.path().trim_end_matches('/').ends_with("/sendspin") {
        return None;
    }
    u.set_port(Some(8927)).ok()?;
    Some(u.to_string())
}

pub fn validate_ws_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err("Некорректный адрес Sendspin.".into());
    }
    if trimmed.contains(['\r', '\n', ' ', '\t', '?', '#']) {
        return Err("Некорректный адрес Sendspin.".into());
    }
    let rest = if let Some(r) = trimmed.strip_prefix("wss://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        r
    } else {
        return Err("Адрес Sendspin должен начинаться с ws:// или wss://.".into());
    };
    if rest.is_empty() {
        return Err("Некорректный адрес Sendspin.".into());
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("Некорректный адрес Sendspin.".into());
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, tail)) = after_bracket.split_once(']') else {
            return Err("Некорректный адрес Sendspin.".into());
        };
        if host.is_empty() {
            return Err("Некорректный адрес Sendspin.".into());
        }
        if !tail.is_empty() {
            let port_str = tail
                .strip_prefix(':')
                .ok_or_else(|| "Некорректный адрес Sendspin.".to_owned())?;
            let port: u16 = port_str
                .parse()
                .map_err(|_| "Некорректный адрес Sendspin.".to_owned())?;
            if port == 0 {
                return Err("Некорректный адрес Sendspin.".into());
            }
        }
    } else if let Some((host, port_str)) = authority.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return Err("Некорректный адрес Sendspin.".into());
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| "Некорректный адрес Sendspin.".to_owned())?;
        if port == 0 {
            return Err("Некорректный адрес Sendspin.".into());
        }
    }
    Ok(trimmed.to_owned())
}

/// Parses a Sendspin binary `AUDIO_CHUNK` (message type `4`).
/// Returns `(timestamp_us, raw_pcm_slice)`.
pub fn parse_audio_chunk(data: &[u8]) -> Option<(i64, &[u8])> {
    if data.len() < AUDIO_CHUNK_HEADER_LEN || data[0] != 4 {
        return None;
    }
    let ts = i64::from_be_bytes([
        data[1], data[2], data[3], data[4], data[5], data[6], data[7], data[8],
    ]);
    Some((ts, &data[AUDIO_CHUNK_HEADER_LEN..]))
}

/// Scales signed 16-bit little-endian PCM samples by `gain`, clamping to `i16` range.
/// Safe on odd-length slices: trailing odd byte is left untouched.
pub fn scale_pcm16_le(pcm: &mut [u8], gain: f32) {
    let g = if gain.is_finite() {
        gain.clamp(0.0, 16.0)
    } else {
        0.0
    };
    if (g - 1.0).abs() < f32::EPSILON {
        return;
    }
    for sample in pcm.chunks_exact_mut(2) {
        let s = i16::from_le_bytes([sample[0], sample[1]]);
        let scaled = (s as f32 * g).round();
        let clamped = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        let bytes = clamped.to_le_bytes();
        sample[0] = bytes[0];
        sample[1] = bytes[1];
    }
}

fn effective_gain(host_gain: f32, volume: u8, muted: bool) -> f32 {
    let hg = if host_gain.is_finite() {
        host_gain.clamp(0.0, 4.0)
    } else {
        1.0
    };
    if muted || volume == 0 {
        return 0.0;
    }
    let vol_factor = (volume as f32 / 100.0).powf(1.5);
    hg * vol_factor
}

fn local_time_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

fn text_msg(value: Value) -> Message {
    Message::text(value.to_string())
}

fn client_state_value(volume: u8, muted: bool) -> Value {
    json!({
        "type": "client/state",
        "payload": {
            "available": true,
            "player": {
                "state": "synchronized",
                "volume": volume,
                "muted": muted
            }
        }
    })
}

fn client_hello_value(client_id: &str, name: &str) -> Value {
    json!({
        "type": "client/hello",
        "payload": {
            "client_id": client_id,
            "name": name,
            "version": 1,
            "supported_roles": ["player@v1"],
            "player@v1_support": {
                "supported_formats": [{
                    "codec": "pcm",
                    "channels": CHANNELS,
                    "sample_rate": SAMPLE_RATE_HZ,
                    "bit_depth": BIT_DEPTH
                }],
                "buffer_capacity": BUFFER_CAPACITY,
                "supported_commands": ["volume", "mute"]
            }
        }
    })
}

struct AplayProcess {
    child: Child,
    stdin: ChildStdin,
    device: Option<String>,
}

impl AplayProcess {
    async fn spawn(aplay_path: &str, device: Option<String>) -> Result<Self, String> {
        let mut cmd = Command::new(aplay_path);
        cmd.args([
            "-q",
            "-f",
            "S16_LE",
            "-r",
            &SAMPLE_RATE_HZ.to_string(),
            "-c",
            &CHANNELS.to_string(),
            "-t",
            "raw",
        ]);
        if let Some(dev) = device.as_deref()
            && is_safe_alsa_device(dev)
        {
            cmd.args(["-D", dev]);
        }
        cmd.env("PATH", DEFAULT_PATH)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("не удалось запустить aplay: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "у aplay нет stdin".to_owned())?;
        Ok(Self {
            child,
            stdin,
            device,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn stop(mut self) {
        // Close stdin first so `aplay` exits via EOF and runs `snd_pcm_close()`,
        // avoiding orphaned/wedged ALSA `dmix` SysV semaphore/shm locks.
        drop(self.stdin);
        if tokio::time::timeout(Duration::from_millis(500), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(200), self.child.wait()).await;
        }
    }
}

fn is_safe_alsa_device(dev: &str) -> bool {
    !dev.is_empty()
        && dev.len() <= 64
        && !dev.starts_with('-')
        && dev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_:.,=!-".contains(c))
}

async fn stop_aplay(aplay: &mut Option<AplayProcess>) {
    if let Some(p) = aplay.take() {
        p.stop().await;
    }
}

struct AplayState {
    proc: Option<AplayProcess>,
    backoff_until: Option<std::time::Instant>,
    timeout_streak: u32,
}

impl AplayState {
    fn new() -> Self {
        Self {
            proc: None,
            backoff_until: None,
            timeout_streak: 0,
        }
    }
}

async fn write_pcm_to_aplay(
    aplay: &mut AplayState,
    sink_mode: &AudioSinkMode,
    device: Option<String>,
    pcm: &[u8],
) {
    let AudioSinkMode::Aplay(aplay_path) = sink_mode else {
        return;
    };
    if pcm.is_empty() {
        return;
    }
    if let Some(until) = aplay.backoff_until {
        if std::time::Instant::now() < until {
            return;
        }
        aplay.backoff_until = None;
    }
    for attempt in 0..2 {
        let needs_restart = match aplay.proc.as_mut() {
            Some(p) => !p.is_alive() || p.device != device,
            None => true,
        };
        if needs_restart {
            stop_aplay(&mut aplay.proc).await;
            match AplayProcess::spawn(aplay_path, device.clone()).await {
                Ok(p) => aplay.proc = Some(p),
                Err(e) => {
                    eprintln!("music-assistant sendspin: {e}");
                    aplay.backoff_until = Some(std::time::Instant::now() + Duration::from_secs(3));
                    return;
                }
            }
        }
        let Some(p) = aplay.proc.as_mut() else { return };
        match tokio::time::timeout(Duration::from_secs(2), p.stdin.write_all(pcm)).await {
            Ok(Ok(())) => {
                aplay.timeout_streak = 0;
                return;
            }
            Ok(Err(e)) => {
                if attempt == 0 {
                    eprintln!("music-assistant sendspin: запись в aplay не удалась: {e}");
                    stop_aplay(&mut aplay.proc).await;
                    continue;
                }
                eprintln!("music-assistant sendspin: запись в aplay не удалась после перезапуска: {e}");
                stop_aplay(&mut aplay.proc).await;
                aplay.backoff_until = Some(std::time::Instant::now() + Duration::from_secs(3));
                return;
            }
            Err(_) => {
                aplay.timeout_streak = aplay.timeout_streak.saturating_add(1);
                if attempt == 0 && aplay.timeout_streak <= 2 {
                    eprintln!("music-assistant sendspin: таймаут записи в aplay (2 с), перезапуск");
                    stop_aplay(&mut aplay.proc).await;
                    continue;
                }
                eprintln!(
                    "music-assistant sendspin: ALSA/dmix не принимает звук (серия таймаутов: {}) — пауза 3 с перед повтором",
                    aplay.timeout_streak
                );
                stop_aplay(&mut aplay.proc).await;
                aplay.backoff_until = Some(std::time::Instant::now() + Duration::from_secs(3));
                return;
            }
        }
    }
}

struct WorkerHandle {
    cancel: watch::Sender<bool>,
    done: Arc<Notify>,
}

/// Callback that builds a YaJarvis `Remote` JSON object for `music.state` notifications.
pub type StateBuilder = Arc<dyn Fn(bool) -> Value + Send + Sync + 'static>;

fn default_state_payload(playing_now: bool) -> Value {
    json!({
        "active": playing_now,
        "playing": playing_now,
        "paused": false,
        "cur": {
            "Title": if playing_now { "Music Assistant" } else { "" },
            "Author": ""
        },
        "status": if playing_now { "Music Assistant" } else { "" }
    })
}

/// Manages the background Sendspin WebSocket connection and PCM playback.
pub struct SendspinWorker {
    host: Arc<dyn HostSink>,
    sink_mode: AudioSinkMode,
    volume_gain: Arc<AtomicU32>,
    playing: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    state_builder: Arc<Mutex<StateBuilder>>,
    handle: Mutex<Option<WorkerHandle>>,
    desired: Mutex<Option<(String, String, String)>>, // (url, client_id, name)
}

impl SendspinWorker {
    pub fn new(host: Arc<dyn HostSink>) -> Self {
        Self::with_sink(host, AudioSinkMode::Aplay("/usr/bin/aplay".into()))
    }

    pub fn with_sink(host: Arc<dyn HostSink>, sink_mode: AudioSinkMode) -> Self {
        Self {
            host,
            sink_mode,
            volume_gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            playing: Arc::new(AtomicBool::new(false)),
            flush_notify: Arc::new(Notify::new()),
            state_builder: Arc::new(Mutex::new(Arc::new(default_state_payload))),
            handle: Mutex::new(None),
            desired: Mutex::new(None),
        }
    }

    pub fn set_state_builder(&self, builder: StateBuilder) {
        *self.state_builder.lock().unwrap_or_else(|e| e.into_inner()) = builder;
    }

    pub fn set_volume_gain(&self, v: f32) {
        let g = if v.is_finite() { v.clamp(0.0, 4.0) } else { 1.0 };
        self.volume_gain.store(g.to_bits(), Ordering::Relaxed);
    }

    pub fn volume_gain(&self) -> f32 {
        f32::from_bits(self.volume_gain.load(Ordering::Relaxed))
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// Immediately stops the current `aplay` buffer and resets `music.pcm`
    /// (used for optimistic flush on `prev`, `next`, and `stop`).
    pub fn flush(&self) {
        self.flush_notify.notify_one();
    }

    /// Enables/reconfigures or stops the background worker.
    /// Restarts the connection only when enabled state, URL, client ID, or name changes.
    pub fn configure(&self, enabled: bool, url: String, client_id: String, name: String) {
        let target = if enabled && !url.trim().is_empty() && !client_id.trim().is_empty() {
            Some((url.trim().to_owned(), client_id.trim().to_owned(), name))
        } else {
            None
        };
        {
            let mut desired = self.desired.lock().unwrap_or_else(|e| e.into_inner());
            if *desired == target {
                return;
            }
            *desired = target.clone();
        }
        self.stop_inner();
        let Some((url, client_id, name)) = target else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let done = Arc::new(Notify::new());
        let done_task = done.clone();
        let host = self.host.clone();
        let sink_mode = self.sink_mode.clone();
        let volume_gain = self.volume_gain.clone();
        let playing = self.playing.clone();
        let flush_notify = self.flush_notify.clone();
        let state_builder = self.state_builder.clone();
        rt.spawn(async move {
            run_supervisor(
                url,
                client_id,
                name,
                host,
                sink_mode,
                volume_gain,
                playing,
                flush_notify,
                state_builder,
                cancel_rx,
            )
            .await;
            done_task.notify_waiters();
        });
        let mut handle = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        *handle = Some(WorkerHandle {
            cancel: cancel_tx,
            done,
        });
    }

    pub fn stop(&self) {
        {
            let mut desired = self.desired.lock().unwrap_or_else(|e| e.into_inner());
            *desired = None;
        }
        self.stop_inner();
    }

    /// Cancels the worker and waits briefly so `aplay` closes via EOF (`snd_pcm_close()`)
    /// instead of being SIGKILLed on shutdown/update.
    pub async fn stop_graceful(&self) {
        {
            let mut desired = self.desired.lock().unwrap_or_else(|e| e.into_inner());
            *desired = None;
        }
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.cancel.send(true);
            let _ = tokio::time::timeout(Duration::from_millis(800), h.done.notified()).await;
        }
    }

    fn stop_inner(&self) {
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.cancel.send(true);
        }
    }
}

impl Drop for SendspinWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_supervisor(
    url: String,
    client_id: String,
    name: String,
    host: Arc<dyn HostSink>,
    sink_mode: AudioSinkMode,
    volume_gain: Arc<AtomicU32>,
    playing: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    state_builder: Arc<Mutex<StateBuilder>>,
    mut cancel: watch::Receiver<bool>,
) {
    let mut backoff = RECONNECT_MIN;
    loop {
        if *cancel.borrow() {
            break;
        }
        let connected = run_connection(
            &url,
            &client_id,
            &name,
            host.clone(),
            &sink_mode,
            &volume_gain,
            &playing,
            &flush_notify,
            &state_builder,
            &mut cancel,
        )
        .await;
        if *cancel.borrow() {
            break;
        }
        if connected {
            backoff = RECONNECT_MIN;
        }
        let sleep = tokio::time::sleep(backoff);
        tokio::select! {
            _ = cancel.changed() => break,
            _ = sleep => {}
        }
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connection(
    url: &str,
    client_id: &str,
    name: &str,
    host: Arc<dyn HostSink>,
    sink_mode: &AudioSinkMode,
    volume_gain: &AtomicU32,
    playing: &AtomicBool,
    flush_notify: &Notify,
    state_builder: &Mutex<StateBuilder>,
    cancel: &mut watch::Receiver<bool>,
) -> bool {
    async fn try_ws_connect(
        target: &str,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        (),
    > {
        let safe = redact_ws_url(target);
        let connect_fut = tokio_tungstenite::connect_async(target);
        tokio::select! {
            _ = cancel.changed() => Err(()),
            res = tokio::time::timeout(Duration::from_secs(8), connect_fut) => match res {
                Ok(Ok((ws, _))) => Ok(ws),
                Ok(Err(e)) => {
                    eprintln!("music-assistant sendspin: ошибка подключения к {safe}: {e}");
                    Err(())
                }
                Err(_) => {
                    eprintln!("music-assistant sendspin: таймаут подключения к {safe}");
                    Err(())
                }
            }
        }
    }

    let (ws, connected_url) = match try_ws_connect(url, cancel).await {
        Ok(ws) => (ws, url.to_owned()),
        Err(()) => {
            if *cancel.borrow() {
                return false;
            }
            let Some(fb) = fallback_sendspin_url(url) else {
                return false;
            };
            eprintln!(
                "music-assistant sendspin: пробую резервный адрес {}",
                redact_ws_url(&fb)
            );
            match try_ws_connect(&fb, cancel).await {
                Ok(ws) => (ws, fb),
                Err(()) => return false,
            }
        }
    };
    eprintln!(
        "music-assistant sendspin: подключено к {}",
        redact_ws_url(&connected_url)
    );
    let (mut write, mut read) = ws.split();

    // 1. client/hello
    if write
        .send(text_msg(client_hello_value(client_id, name)))
        .await
        .is_err()
    {
        return false;
    }

    // 2. wait for server/hello
    let hello_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let now = Instant::now();
        if now >= hello_deadline {
            eprintln!("music-assistant sendspin: таймаут server/hello");
            return false;
        }
        tokio::select! {
            _ = cancel.changed() => return false,
            res = tokio::time::timeout_at(hello_deadline, read.next()) => match res {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                        match v.get("type").and_then(Value::as_str) {
                            Some("server/hello") => {
                                break;
                            }
                            Some("server/error") | Some("server/init") => {
                                eprintln!("music-assistant sendspin: отказ сервера на hello");
                                return false;
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Some(Ok(Message::Ping(p)))) => {
                    let _ = write.send(Message::Pong(p)).await;
                }
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return false,
                _ => return false,
            }
        }
    }

    // 3. client/state
    let mut volume: u8 = 100;
    let mut muted = false;
    if write.send(text_msg(client_state_value(volume, muted))).await.is_err() {
        return false;
    }

    let mut is_first = true;
    let mut aplay = AplayState::new();
    let mut tick = interval_at(Instant::now() + TIME_SYNC_INTERVAL, TIME_SYNC_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let report_state = |playing_now: bool| {
        playing.store(playing_now, Ordering::Relaxed);
        let host = host.clone();
        let builder = state_builder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let payload = builder(playing_now);
        async move {
            let _ = host
                .call("music.state", payload, Duration::from_secs(2))
                .await;
        }
    };

    let mut was_playing = false;
    loop {
        tokio::select! {
            r = cancel.changed() => {
                let _ = r;
                break;
            }
            _ = flush_notify.notified() => {
                stop_aplay(&mut aplay.proc).await;
                is_first = true;
                let _ = host
                    .call("music.pcm", json!({"first": true, "pcm": ""}), Duration::from_secs(5))
                    .await;
            }
            _ = tick.tick() => {
                let msg = json!({
                    "type": "client/time",
                    "payload": { "client_transmitted": local_time_us() }
                });
                if write.send(text_msg(msg)).await.is_err() {
                    break;
                }
            }
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        let payload = val.get("payload").unwrap_or(&Value::Null);
                        match msg_type {
                            "server/hello" | "server/time" | "server/state"
                            | "group/update" | "server/activate" => {}
                            "stream/start" => {
                                is_first = true;
                                was_playing = true;
                                report_state(true).await;
                            }
                            "stream/clear" => {
                                stop_aplay(&mut aplay.proc).await;
                                is_first = true;
                                let _ = host
                                    .call("music.pcm", json!({"first": true, "pcm": ""}), Duration::from_secs(5))
                                    .await;
                            }
                            "stream/end" => {
                                stop_aplay(&mut aplay.proc).await;
                                is_first = true;
                                was_playing = false;
                                let _ = host
                                    .call("music.pcm", json!({"first": true, "pcm": ""}), Duration::from_secs(5))
                                    .await;
                                report_state(false).await;
                            }
                            "server/command" => {
                                let mut changed = false;
                                if let Some(player) = payload.get("player") {
                                    match player.get("command").and_then(Value::as_str) {
                                        Some("volume") => {
                                            if let Some(v) = player.get("volume").and_then(Value::as_i64) {
                                                volume = v.clamp(0, 100) as u8;
                                                changed = true;
                                            }
                                        }
                                        Some("mute") => {
                                            if let Some(m) = player.get("mute").and_then(Value::as_bool) {
                                                muted = m;
                                                changed = true;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if changed {
                                    if write.send(text_msg(client_state_value(volume, muted))).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        let Some((_ts, pcm_raw)) = parse_audio_chunk(&data) else {
                            continue;
                        };
                        let aligned_len = pcm_raw.len() & !3;
                        if aligned_len == 0 {
                            continue;
                        }
                        if !was_playing {
                            was_playing = true;
                            report_state(true).await;
                        }
                        let usable = &pcm_raw[..aligned_len];
                        for chunk in usable.chunks(MAX_PCM_CHUNK_RAW) {
                            // Apply volume/ducking gain BEFORE `music.pcm` so the YaJarvis core
                            // feeds the exact playback level into `jarvis-vqe`'s AEC reference socket.
                            let mut scaled = chunk.to_vec();
                            let host_gain = f32::from_bits(volume_gain.load(Ordering::Relaxed));
                            let gain = effective_gain(host_gain, volume, muted);
                            if (gain - 1.0).abs() > 0.001 {
                                scale_pcm16_le(&mut scaled, gain);
                            }
                            let encoded = B64.encode(&scaled);
                            debug_assert!(encoded.len() <= MAX_PCM_BASE64_CHARS);
                            let first = is_first;
                            is_first = false;
                            let resp = host
                                .call(
                                    "music.pcm",
                                    json!({"first": first, "pcm": encoded}),
                                    Duration::from_secs(5),
                                )
                                .await;
                            let (pcm_to_play, device) = match resp {
                                Ok(val) => {
                                    let device = val
                                        .get("device")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    match val.get("pcm").and_then(Value::as_str) {
                                        Some(b64) if !b64.is_empty() => match B64.decode(b64) {
                                            Ok(decoded) if !decoded.is_empty() => (Some(decoded), device),
                                            Ok(_) => (None, device),
                                            Err(_) => (Some(scaled.clone()), device),
                                        },
                                        Some(_) => (None, device),
                                        None => (Some(scaled.clone()), device),
                                    }
                                }
                                Err(e) => {
                                    eprintln!("music-assistant sendspin: music.pcm error: {e}");
                                    (Some(scaled.clone()), None)
                                }
                            };
                            if let Some(out) = pcm_to_play {
                                write_pcm_to_aplay(&mut aplay, sink_mode, device, &out).await;
                            } else if let Some(dev) = device {
                                // Ensure device change is applied even if core queued/returned empty pcm.
                                if aplay.proc.as_ref().is_some_and(|p| p.device != Some(dev.clone())) {
                                    stop_aplay(&mut aplay.proc).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = write.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }

    stop_aplay(&mut aplay.proc).await;
    if was_playing || playing.load(Ordering::Relaxed) {
        let _ = host
            .call("music.pcm", json!({"first": true, "pcm": ""}), Duration::from_secs(5))
            .await;
        report_state(false).await;
    }
    let _ = write.close().await;
    true
}
