use crate::capture_recovery::CaptureRecovery;
use crate::clipboard::Packet as ClipboardPacket;
use crate::input_recovery::InputRecovery;
use farsail_client::{NativeClient, file_runtime::NativeFiles};
use farsail_core::RemotePermission;
use farsail_media::{
    BASELINE_PAYLOAD_BPS, ByteBudget, JpegFrame, MediaWindow, StreamDemand, VideoProfile,
    ViewportRequest, wait_for_ack,
};
use farsail_transport::{Channel, Frame, Session};
use farsail_windows::{
    Capture, Display, Input, InputSink, displays, foreground_window, input_context_ready,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Semaphore, watch};
type ClipboardReply = (u64, tokio::sync::oneshot::Sender<Result<(), String>>);

#[derive(Default, Clone)]
struct ConnectionTrace(Arc<StdMutex<Option<std::sync::mpsc::SyncSender<Value>>>>);
impl ConnectionTrace {
    fn start(&self, path: std::path::PathBuf) {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Value>(128);
        if std::thread::Builder::new()
            .name("farsail-connection-trace".into())
            .spawn(move || {
                use std::io::Write;
                for entry in receiver {
                    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= 2 * 1024 * 1024) {
                        let previous = path.with_file_name("connections.previous.jsonl");
                        let _ = std::fs::remove_file(&previous);
                        let _ = std::fs::rename(&path, previous);
                    }
                    if let Ok(mut file) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        let _ = writeln!(file, "{entry}");
                    }
                }
            })
            .is_ok()
        {
            *self.0.lock().unwrap() = Some(sender);
        }
    }
    fn input_send_failed(&self, live: &Live, detail: &'static str) {
        self.record(json!({"at_ms":trace_time_ms(),"event":"input_send_failed",
            "session":live.session.id(),"connection":live.session.stable_id(),
            "host":live.host,"detail":detail}));
    }
    fn record(&self, entry: Value) {
        if let Some(sender) = self.0.lock().unwrap().as_ref() {
            let _ = sender.try_send(entry);
        }
    }
}
fn trace_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as u64)
}

fn wait_capture_retry(delay: Duration, active: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + delay;
    loop {
        if !active() {
            return false;
        }
        let remaining = until.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn end_capture(
    live: &Live,
    trace: &ConnectionTrace,
    failed: &AtomicBool,
    stage: &str,
    detail: &str,
) {
    let detail: String = detail.chars().take(512).collect();
    trace.record(json!({"at_ms":trace_time_ms(),"event":"capture_failed","session":live.session.id(),"host":true,"stage":stage,"detail":detail}));
    *live.error.lock().unwrap() = Some(detail);
    failed.store(true, Ordering::SeqCst);
    // Preserve the precise cause before dropping the media producer.
    live.session.close_with_reason("capture_failed");
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InputState {
    generation: u64,
    blocked: bool,
    message: Option<String>,
}

// Separate from FSB1 so older peers still understand global input refusal.
#[derive(Clone, Copy, Default, Serialize)]
struct MouseState {
    generation: u64,
    rejected: bool,
}

fn activate_capture(
    current: &StdMutex<Option<(Display, u64)>>,
    layout: &AtomicU64,
    display: &Display,
) -> u64 {
    let mut current = current.lock().unwrap();
    if let Some((active, version)) = current.as_ref()
        && active == display
    {
        return *version;
    }
    let version = layout.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    *current = Some((display.clone(), version));
    version
}

#[derive(Default)]
struct MouseRecovery {
    first_failure: Option<std::time::Instant>,
    failures: u32,
    refreshed: bool,
    last_refresh: Option<std::time::Instant>,
}
impl MouseRecovery {
    fn observe(&mut self, rejected: bool, now: std::time::Instant) -> bool {
        if !rejected {
            self.first_failure = None;
            self.failures = 0;
            self.refreshed = false;
            return false;
        }
        self.failures = self.failures.saturating_add(1);
        let first = *self.first_failure.get_or_insert(now);
        if !self.refreshed
            && self.failures >= 3
            && now.duration_since(first) >= Duration::from_millis(500)
            && self
                .last_refresh
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(30))
        {
            self.refreshed = true;
            self.last_refresh = Some(now);
            return true;
        }
        false
    }
}

fn recoverable_mouse(input: &Input, selected: u32) -> bool {
    let (display, x, y) = match input {
        Input::Move { display, x, y, .. }
        | Input::Button {
            display,
            x,
            y,
            down: true,
            ..
        }
        | Input::Wheel { display, x, y, .. } => (*display, *x, *y),
        _ => return false,
    };
    display == selected
        && x.is_finite()
        && y.is_finite()
        && (0.0..=1.0).contains(&x)
        && (0.0..=1.0).contains(&y)
}
impl MouseState {
    fn update(&mut self, rejected: bool) -> Option<Vec<u8>> {
        if self.rejected == rejected {
            return None;
        }
        self.generation = self.generation.saturating_add(1);
        self.rejected = rejected;
        let mut bytes = b"FSG1".to_vec();
        bytes.extend_from_slice(&self.generation.to_be_bytes());
        bytes.push(u8::from(rejected));
        Some(bytes)
    }
    fn accept(&mut self, bytes: &[u8]) {
        if bytes.len() != 13 || !bytes.starts_with(b"FSG1") || bytes[12] > 1 {
            return;
        }
        let generation = u64::from_be_bytes(bytes[4..12].try_into().unwrap());
        if generation > self.generation {
            self.generation = generation;
            self.rejected = bytes[12] == 1;
        }
    }
}
impl InputState {
    fn allows_input(&self, payload: &[u8], observed: Option<u64>) -> bool {
        payload == b"FSR1"
            || payload == b"FSR2"
            || payload == b"FSR3"
            || (!self.blocked && observed == Some(self.generation))
    }
    fn recovery_hint(&self, bytes: &[u8]) -> Option<u64> {
        recovery_generation(bytes, b"FSU1")
            .filter(|generation| self.blocked && *generation == self.generation)
    }
    fn update(&mut self, error: Option<&farsail_windows::Error>) {
        self.generation = self.generation.saturating_add(1);
        self.blocked = error.is_some();
        self.message = error.map(|e| match e {
            farsail_windows::Error::Injection { inserted, expected, code } => format!("被控端暂停鼠标键盘控制：Windows 已执行 {inserted}/{expected} 个输入，错误码 {code}。请让对方返回普通桌面或应用后，点击“重试控制”。画面连接仍保留。"),
            _ => "被控端暂停鼠标键盘控制，尚未能松开全部按键。请让对方返回普通桌面或应用后，点击“重试控制”。画面连接仍保留。".into(),
        });
    }
    fn packet(&self) -> Vec<u8> {
        let mut bytes = b"FSB1".to_vec();
        bytes.extend(serde_json::to_vec(self).unwrap());
        bytes
    }
    fn accept(&mut self, bytes: &[u8]) {
        if bytes.len() > 768 || !bytes.starts_with(b"FSB1") {
            return;
        }
        if let Ok(next) = serde_json::from_slice::<Self>(&bytes[4..])
            && next.generation > self.generation
            && next.blocked == next.message.is_some()
            && next
                .message
                .as_ref()
                .is_none_or(|message| message.len() <= 640)
        {
            *self = next;
        }
    }
}

fn recovery_packet(tag: &[u8; 4], generation: u64) -> Vec<u8> {
    let mut bytes = tag.to_vec();
    bytes.extend_from_slice(&generation.to_be_bytes());
    bytes
}

fn recovery_generation(bytes: &[u8], tag: &[u8; 4]) -> Option<u64> {
    if bytes.len() != 12 || &bytes[..4] != tag {
        return None;
    }
    Some(u64::from_be_bytes(bytes[4..12].try_into().ok()?))
}

fn ended_message(reason: &str) -> &'static str {
    match reason {
        "media_timeout" => "画面传输连续超时，正在等待重新授权连接",
        "network_timeout" => "网络连接中断，正在等待重新授权连接",
        "stalled_peer_stream" => "画面请求持续超时且连接已中断，正在向原设备重新申请连接。",
        "lease_expired" => "原连接授权已到期，正在核对原设备并重新申请连接。",
        "authorization_failed" => "授权检查失败或已被撤销，会话已安全结束",
        "renewal_failed" => "原连接授权未能续期，正在核对原授权并重新申请连接。",
        "input_failed" => "被控端无法执行输入；请检查窗口权限、UAC 或桌面切换",
        "input_sequence" => "输入消息缺失或顺序异常，会话已安全结束",
        "input_queue_timeout" => "本机输入队列拥塞，正在核对原设备授权并重新连接。",
        "capture_failed" => "被控端屏幕采集中断，请重试连接",
        "stopped" => "会话已结束，画面与输入已停止",
        _ => "对方已结束连接或授权失效，画面与输入已停止",
    }
}
fn retryable_end(reason: &str) -> bool {
    matches!(reason,
        "network_timeout" | "media_timeout" | "lease_expired" | "renewal_failed" | "stalled_peer_stream" | "input_queue_timeout")
}

#[derive(Default)]
struct StreamStall {
    frame_ms: u64,
    requested_since_ms: Option<u64>,
    last_request_ms: u64,
    last_evidence_ms: u64,
    first_demand_ms: Option<u64>,
    latest_demand_ms: Option<u64>,
    slow_path_since_ms: Option<u64>,
    last_sample_ms: u64,
    visible_stall_since: Option<tokio::time::Instant>,
}

impl StreamStall {
    fn visible_video_stalled(&mut self, now: tokio::time::Instant, visible: bool) -> bool {
        if !visible {
            self.visible_stall_since = None;
            return false;
        }
        let since = *self.visible_stall_since.get_or_insert(now);
        now.duration_since(since) >= Duration::from_secs(18)
    }

    fn observe(&mut self, now: u64, last_frame: u64, requested: bool, rtt_ms: Option<u64>) -> bool {
        if self.frame_ms != last_frame {
            *self = Self { frame_ms: last_frame, ..Self::default() };
        }
        // Hidden tabs request a frame in bursts. A pause between requests is
        // expected; it cannot erase the fact that the same frame was returned
        // across two distinct requests. A fresh frame clears all evidence.
        if now.saturating_sub(self.last_sample_ms) > 8_000 {
            self.slow_path_since_ms = None;
            self.first_demand_ms = None;
            self.latest_demand_ms = None;
        }
        self.last_sample_ms = now;
        if requested && last_frame != 0 {
            self.first_demand_ms.get_or_insert(now);
            self.latest_demand_ms = Some(now);
        }
        if rtt_ms.is_some_and(|rtt| rtt >= 1_000) {
            self.slow_path_since_ms.get_or_insert(now);
        } else {
            self.slow_path_since_ms = None;
        }
        if !requested || last_frame == 0 || !rtt_ms.is_some_and(|rtt| rtt >= 2_000) {
            self.requested_since_ms = None;
            return false;
        }
        if now.saturating_sub(self.last_request_ms) > 8_000 {
            self.requested_since_ms = None;
        }
        self.last_request_ms = now;
        let since = *self.requested_since_ms.get_or_insert(now);
        if now.saturating_sub(since) >= 8_000 && now.saturating_sub(last_frame) >= 20_000 {
            self.last_evidence_ms = now;
            return true;
        }
        false
    }

    fn stalled(&self, now: u64, last_frame: u64) -> bool {
        let evidence = self.last_evidence_ms;
        self.frame_ms == last_frame && last_frame != 0 && evidence > last_frame
            && now >= evidence && now - evidence <= 15_000 && now - last_frame >= 20_000
    }

    fn close_reason(&self, raw: &'static str, legacy_peer_close: bool, now: u64, last_frame: u64) -> &'static str {
        // Only use the shorter, intermittent-demand signal after an actual
        // generic peer close. It must never tear down a still-open connection.
        let interrupted = self.frame_ms == last_frame && last_frame != 0
            && now.saturating_sub(last_frame) >= 12_000
            && now.saturating_sub(self.last_sample_ms) <= 6_000
            && self.slow_path_since_ms.is_some_and(|t| self.last_sample_ms.saturating_sub(t) >= 4_000)
            && self.first_demand_ms.zip(self.latest_demand_ms).is_some_and(|(first, latest)|
                latest.saturating_sub(first) >= 8_000 && now.saturating_sub(latest) <= 6_000);
        if raw == "session_ended" && legacy_peer_close && (self.stalled(now, last_frame) || interrupted) {
            "stalled_peer_stream"
        } else {
            raw
        }
    }
}
/// Independent QUIC streams can arrive out of order. Retain at most 32 small
/// commands for 2 seconds; never apply a later keyup before its keydown.
#[derive(Default)]
struct InputOrder {
    last: u64,
    pending: BTreeMap<u64, Vec<u8>>,
    deadline: Option<tokio::time::Instant>,
}
impl InputOrder {
    fn push(&mut self, seq: u64, bytes: Vec<u8>) -> Result<Vec<Vec<u8>>, ()> {
        if seq <= self.last || seq - self.last > 32 || self.pending.contains_key(&seq) {
            return Err(());
        }
        self.pending.insert(seq, bytes);
        let mut ready = Vec::new();
        while let Some(bytes) = self.pending.remove(&(self.last + 1)) {
            self.last += 1;
            ready.push(bytes);
        }
        if self.pending.is_empty() {
            self.deadline = None;
        } else if self.deadline.is_none() {
            self.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
        }
        Ok(ready)
    }
}

#[derive(Default)]
struct ViewerDemand {
    generation: u64,
    visible: bool,
}

struct Live {
    session: Session,
    host: bool,
    alive: Arc<AtomicBool>,
    selected: Arc<AtomicU32>,
    layout: Arc<AtomicU64>,
    current: Arc<StdMutex<Option<(Display, u64)>>>,
    input: Arc<StdMutex<InputSink>>,
    input_state: Arc<StdMutex<InputState>>,
    mouse_state: Arc<StdMutex<MouseState>>,
    capture_revision: Arc<AtomicU64>,
    video_profile: Arc<StdMutex<VideoProfile>>,
    video_request: AtomicU64,
    video_supported: AtomicBool,
    video_max_profile: AtomicU32,
    viewport_supported: AtomicBool,
    viewport_edge: AtomicU32,
    frame_width: AtomicU32,
    frame_height: AtomicU32,
    frame_bytes: AtomicU64,
    displays: Arc<StdMutex<Vec<Display>>>,
    error: Arc<StdMutex<Option<String>>>,
    frame: watch::Receiver<Option<Vec<u8>>>,
    send_sequence: AtomicU64,
    send_lock: Arc<Mutex<()>>,
    send_permits: Semaphore,
    input_waiters: Semaphore,
    auto_resume_sending: AtomicBool,
    file_supported: AtomicBool,
    peer_android: AtomicBool,
    clipboard_serial: AtomicU64,
    clipboard_gate: Mutex<()>,
    clipboard_reply: StdMutex<Option<ClipboardReply>>,
    clipboard_target: StdMutex<Option<(u64, farsail_windows::ForegroundWindow)>>,
    received_frames: AtomicU64,
    accepted_frames: AtomicU64,
    delivered_frames: AtomicU64,
    video_demand: watch::Sender<StreamDemand>,
    viewer_demand: StdMutex<ViewerDemand>,
    demand_supported: AtomicBool,
    received_bytes: AtomicU64,
    last_frame_ms: AtomicU64,
    last_trace_ms: AtomicU64,
    stream_stall: StdMutex<StreamStall>,
}
impl Live {
    fn closed_status(&self) -> Value {
        let reason = self.stream_stall.lock().unwrap().close_reason(
            self.session.end_reason(), self.session.is_legacy_generic_close(), trace_time_ms(),
            self.last_frame_ms.load(Ordering::Relaxed),
        );
        let error = self.error.lock().unwrap().clone().unwrap_or_else(|| ended_message(reason).into());
        json!({"id":self.session.id(),"state":"closed","rtt_ms":null,"permission":self.session.permission(),
            "sharing":self.host,"verification_code":self.session.verification_code().ok(),
            "displays":*self.displays.lock().unwrap(),"error":error,"reason":reason,"retryable":retryable_end(reason),
            "accepted_frames":self.accepted_frames.load(Ordering::Relaxed)})
    }

    fn active(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn publish_viewer_demand(&self, demand: &ViewerDemand) {
        let active = demand.visible;
        self.video_demand.send_if_modified(|current| {
            if current.active == active {
                return false;
            }
            *current = StreamDemand {
                generation: current.generation + 1,
                active,
            };
            true
        });
    }
}

async fn send_media(
    session: Session,
    alive: Arc<AtomicBool>,
    video_profile: Arc<StdMutex<VideoProfile>>,
    mut rx: watch::Receiver<Option<Vec<u8>>>,
    mut ack_rx: watch::Receiver<u64>,
    mut demand: watch::Receiver<StreamDemand>,
) {
    let mut budget = ByteBudget::new(BASELINE_PAYLOAD_BPS);
    let mut missed = 0;
    let mut window = MediaWindow::default();
    let mut last_progress = tokio::time::Instant::now();
    let mut demand_open = true;
    'sending: loop {
        if !alive.load(Ordering::SeqCst) {
            break;
        }
        match window.acknowledge(*ack_rx.borrow_and_update()) {
            Ok(true) => {
                missed = 0;
                last_progress = tokio::time::Instant::now();
            }
            Ok(false) => (),
            Err(_) => {
                session.close_with_reason("invalid_media_ack");
                break;
            }
        }
        let deadline = Duration::from_secs(if video_profile.lock().unwrap().profile >= 2 {
            5
        } else {
            2
        });
        let remaining = deadline.saturating_sub(last_progress.elapsed());
        if let Some(sequence) = window.blocked_on() {
            if !wait_for_ack(&mut ack_rx, sequence, remaining).await {
                missed += 1;
                last_progress = tokio::time::Instant::now();
                if missed >= 3 {
                    session.close_with_reason("media_timeout");
                    break;
                }
                // A timed-out receive may have discarded both in-flight
                // frames. Permit one latest-frame probe instead of waiting
                // forever for ACKs that cannot arrive. Keep the miss counter.
                let _ = window.retry_stalled();
            }
            continue;
        }
        let video_active = demand.borrow().active;
        if !video_active {
            tokio::select! {
                changed = demand.changed(), if demand_open => { demand_open = changed.is_ok(); }
                _ = ack_rx.changed() => (),
                _ = tokio::time::sleep(Duration::from_millis(50)) => (),
            }
            continue;
        }
        tokio::select! {
            changed = demand.changed(), if demand_open => {
                demand_open = changed.is_ok();
                continue;
            }
            changed = rx.changed() => {
                if changed.is_err() { break; }
            }
            changed = ack_rx.changed() => {
                if changed.is_err() { break; }
                continue;
            }
            _ = tokio::time::sleep(remaining), if !window.is_empty() => {
                missed += 1;
                last_progress = tokio::time::Instant::now();
                if missed >= 3 {
                    session.close_with_reason("media_timeout");
                    break;
                }
                continue;
            }
        }
        let (bytes, sequence) = loop {
            if !alive.load(Ordering::SeqCst) {
                break 'sending;
            }
            let Some(bytes) = rx.borrow_and_update().clone() else {
                continue 'sending;
            };
            let frame = match JpegFrame::from_wire(&bytes) {
                Ok(frame) => frame,
                Err(_) => break 'sending,
            };
            let age = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(u64::MAX, |t| t.as_millis() as u64)
                .saturating_sub(frame.meta.captured_ms);
            let max_age = if frame.meta.width.max(frame.meta.height) > 1920 {
                2000
            } else {
                700
            };
            if age > max_age {
                continue 'sending;
            }
            let wait = budget.charge(bytes.len());
            if !wait.is_zero() {
                tokio::time::sleep(wait.min(Duration::from_millis(200))).await;
                continue;
            }
            break (bytes, frame.meta.sequence);
        };
        let was_empty = window.is_empty();
        if window.sent(sequence).is_err() {
            break;
        }
        if was_empty {
            last_progress = tokio::time::Instant::now();
        }
        let sent = session
            .send(Frame {
                channel: Channel::Media,
                bytes,
            })
            .await;
        if sent.is_err() && !matches!(sent, Err(farsail_transport::Error::Timeout)) {
            break;
        }
        if sent.is_err() {
            window.failed(sequence);
            missed += 1;
            last_progress = tokio::time::Instant::now();
            if missed >= 3 {
                session.close_with_reason("media_timeout");
                break;
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    session.close();
}

pub struct RemoteRuntime {
    trace: ConnectionTrace,
    updating: AtomicBool,
    client: Arc<NativeClient>,
    sessions: Mutex<HashMap<String, Arc<Live>>>,
    finished: Mutex<HashMap<String, Value>>,
    files: Arc<NativeFiles>,
    // Explorer may still be copying after the session closes. Keep verified
    // clipboard sources until application exit rather than deleting them early.
    staging: Option<tempfile::TempDir>,
}
impl RemoteRuntime {
    pub fn new(client: Arc<NativeClient>, files: Arc<NativeFiles>) -> Arc<Self> {
        let runtime = Arc::new(Self {
            trace: ConnectionTrace::default(),
            client,
            sessions: Mutex::new(HashMap::new()),
            updating: AtomicBool::new(false),
            finished: Mutex::new(HashMap::new()),
            files,
            staging: tempfile::Builder::new()
                .prefix("farsail-clipboard-")
                .tempdir()
                .ok(),
        });
        let mut receiver = runtime.client.subscribe_sessions();
        let owner = runtime.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok((session, host)) => owner.attach(session, host).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
        runtime
    }

    pub fn enable_diagnostics(&self, path: std::path::PathBuf) {
        self.trace.start(path);
    }
    pub(crate) fn trace_recovery(&self, id: &str, attempt: u32, stage: &str, outcome: &str) {
        self.trace.record(json!({"at_ms":trace_time_ms(), "event":"viewer_recovery",
            "session":id,"attempt":attempt,"stage":stage,"outcome":outcome}));
    }
    fn trace_session(&self, live: &Live, event: &str, detail: Option<&str>) {
        let now = trace_time_ms();
        let (path, rtt) = live.session.path();
        let last = live.last_frame_ms.load(Ordering::Relaxed);
        self.trace.record(json!({"at_ms":now,"event":event,"session":live.session.id(),
            "connection":live.session.stable_id(),"host":live.host,"path":path,"rtt_ms":rtt,"detail":detail,
            "video_requested":live.video_demand.borrow().active,"video_demand_supported":live.demand_supported.load(Ordering::SeqCst),
            "viewport_supported":live.viewport_supported.load(Ordering::SeqCst),"viewport_edge":live.viewport_edge.load(Ordering::SeqCst),
            "frame_width":live.frame_width.load(Ordering::Relaxed),"frame_height":live.frame_height.load(Ordering::Relaxed),"frame_bytes":live.frame_bytes.load(Ordering::Relaxed),
            "received_frames":live.received_frames.load(Ordering::Relaxed),"delivered_frames":live.delivered_frames.load(Ordering::Relaxed),
            "received_bytes":live.received_bytes.load(Ordering::Relaxed),"frame_age_ms":if last==0 {None}else{Some(now.saturating_sub(last))},
            "display_count":live.displays.lock().unwrap().len(),"error":live.error.lock().unwrap().as_ref().map(|s|s.chars().take(512).collect::<String>()),"reason":if live.session.is_open_now(){None}else{Some(live.session.end_reason())},
            "legacy_peer_close":if event=="closed"{Some(live.session.is_legacy_generic_close())}else{None}}));
    }

    async fn attach(self: &Arc<Self>, session: Session, host: bool) {
        if session.permission() == RemotePermission::Files {
            return;
        }
        if host && !self.client.hosting_enabled() {
            session.close();
            return;
        }
        let mut sessions = self.sessions.lock().await;
        if self.updating.load(Ordering::SeqCst)
            || sessions.contains_key(session.id())
            || (host
                && sessions
                    .values()
                    .any(|s| s.host && s.alive.load(Ordering::SeqCst)))
        {
            session.close();
            return;
        }
        let layout = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |t| t.as_millis() as u64);
        let (tx, rx) = watch::channel(None);
        let directory = if session.permission() == RemotePermission::Control {
            self.staging.as_ref().and_then(|root| {
                tempfile::Builder::new()
                    .prefix("session-")
                    .tempdir_in(root.path())
                    .ok()
            })
        } else {
            None
        };
        let file_ready = if let Some(directory) = directory {
            self.files
                .attach_control(session.clone(), host, directory.keep());
            self.files.status(Some(session.id())).is_ok()
        } else {
            false
        };
        let live = Arc::new(Live {
            session: session.clone(),
            host,
            alive: Arc::new(AtomicBool::new(true)),
            selected: Arc::new(AtomicU32::new(1)),
            layout: Arc::new(AtomicU64::new(layout)),
            current: Arc::new(StdMutex::new(None)),
            input: Arc::new(StdMutex::new(InputSink::default())),
            input_state: Arc::new(StdMutex::new(InputState::default())),
            mouse_state: Arc::new(StdMutex::new(MouseState::default())),
            capture_revision: Arc::new(AtomicU64::new(0)),
            video_profile: Arc::new(StdMutex::new(VideoProfile::default())),
            video_request: AtomicU64::new(0),
            video_supported: AtomicBool::new(false),
            video_max_profile: AtomicU32::new(1),
            viewport_supported: AtomicBool::new(false),
            viewport_edge: AtomicU32::new(0),
            frame_width: AtomicU32::new(0),
            frame_height: AtomicU32::new(0),
            frame_bytes: AtomicU64::new(0),
            displays: Arc::new(StdMutex::new(Vec::new())),
            error: Arc::new(StdMutex::new(None)),
            frame: rx,
            send_sequence: AtomicU64::new(0),
            send_lock: Arc::new(Mutex::new(())),
            send_permits: Semaphore::new(32),
            input_waiters: Semaphore::new(4),
            auto_resume_sending: AtomicBool::new(false),
            file_supported: AtomicBool::new(false),
            peer_android: AtomicBool::new(false),
            clipboard_serial: AtomicU64::new(0),
            clipboard_gate: Mutex::new(()),
            clipboard_reply: StdMutex::new(None),
            clipboard_target: StdMutex::new(None),
            received_frames: AtomicU64::new(0),
            accepted_frames: AtomicU64::new(0),
            delivered_frames: AtomicU64::new(0),
            video_demand: watch::channel(StreamDemand::default()).0,
            viewer_demand: StdMutex::new(ViewerDemand {
                visible: true,
                ..ViewerDemand::default()
            }),
            demand_supported: AtomicBool::new(false),
            received_bytes: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(0),
            last_trace_ms: AtomicU64::new(0),
            stream_stall: StdMutex::default(),
        });
        sessions.insert(session.id().into(), live.clone());
        drop(sessions);
        self.trace_session(&live, "attached", None);
        let owner = self.clone();
        tokio::spawn(async move {
            if file_ready && host {
                let _ = live
                    .session
                    .send(Frame {
                        channel: Channel::Media,
                        bytes: b"FSFC1".to_vec(),
                    })
                    .await;
            }
            if host {
                owner.run_host(live.clone()).await;
            } else {
                owner.run_viewer(live.clone(), tx).await;
            }
            live.alive.store(false, Ordering::SeqCst);
            owner.files.stop(live.session.id());
            if let Err(e) = live.input.lock().unwrap().release_all() {
                *live.error.lock().unwrap() = Some(format!("input cleanup incomplete: {e}"));
            }
            let status = live.closed_status();
            owner.trace_session(&live, "closed", status["reason"].as_str());
            live.session.close();
            owner.remember_closed(live.session.id(), status).await;
            let mut sessions = owner.sessions.lock().await;
            if sessions
                .get(live.session.id())
                .is_some_and(|s| Arc::ptr_eq(s, &live))
            {
                sessions.remove(live.session.id());
            }
        });
    }

    async fn run_host(&self, live: Arc<Live>) {
        let list = match displays() {
            Ok(list) if !list.is_empty() => list,
            Ok(_) => {
                *live.error.lock().unwrap() = Some("no interactive display".into());
                self.client.disable_host_local();
                let _ = self.client.set_host_capability(false).await;
                return;
            }
            Err(e) => {
                *live.error.lock().unwrap() = Some(e.to_string());
                self.client.disable_host_local();
                let _ = self.client.set_host_capability(false).await;
                return;
            }
        };
        *live.displays.lock().unwrap() = list.clone();
        let mut packet = b"FSL1".to_vec();
        packet.extend_from_slice(&serde_json::to_vec(&list).unwrap());
        if live
            .session
            .send(Frame {
                channel: Channel::Media,
                bytes: packet,
            })
            .await
            .is_err()
        {
            return;
        }
        let (tx, rx) = watch::channel::<Option<Vec<u8>>>(None);
        let initial_profile = *live.video_profile.lock().unwrap();
        let _ = live
            .session
            .send(Frame {
                channel: Channel::Media,
                bytes: b"FSW0".to_vec(),
            })
            .await;
        let _ = live
            .session
            .send(Frame {
                channel: Channel::Media,
                bytes: b"FSV1\x03".to_vec(),
            })
            .await;
        let _ = live
            .session
            .send(Frame {
                channel: Channel::Media,
                bytes: initial_profile.packet(b"FSP1"),
            })
            .await;
        let (ack_tx, ack_rx) = watch::channel(0u64);
        let alive = live.alive.clone();
        let selected = live.selected.clone();
        let current = live.current.clone();
        let error = live.error.clone();
        let capture_failed = Arc::new(AtomicBool::new(false));
        let worker_failed = capture_failed.clone();
        let worker_live = live.clone();
        let trace = self.trace.clone();
        let client = self.client.clone();
        let layout = live.layout.clone();
        let video_profile = live.video_profile.clone();
        let capture_revision = live.capture_revision.clone();
        tokio::task::spawn_blocking(move || {
            let mut capture: Option<Capture> = None;
            let mut last_id = 0;
            let mut last_profile = u8::MAX;
            let mut last_revision = 0;
            let mut sequence = 0;
            let mut last_frame: Option<JpegFrame> = None;
            let mut last_emit = std::time::Instant::now();
            let mut recovery = CaptureRecovery::default();
            let mut capture_has_frame = false;
            let mut last_reset = None;
            while alive.load(Ordering::SeqCst)
                && client.hosting_enabled()
                && worker_live.session.is_open_now()
            {
                let frame_started = std::time::Instant::now();
                if recovery.timed_out(frame_started) {
                    end_capture(
                        &worker_live,
                        &trace,
                        &worker_failed,
                        "recovery_timeout",
                        &format!(
                            "capture recovery timed out waiting for a fresh frame; last error: {}",
                            last_reset.as_deref().unwrap_or("capture reset")
                        ),
                    );
                    break;
                }
                let id = selected.load(Ordering::SeqCst);
                let profile = video_profile.lock().unwrap().profile;
                let revision = capture_revision.load(Ordering::SeqCst);
                let mut capture_stage = "frame";
                let result = (|| -> farsail_windows::Result<Option<JpegFrame>> {
                    if id != last_id
                        || profile != last_profile
                        || revision != last_revision
                        || capture.is_none()
                    {
                        if id != last_id || revision != last_revision {
                            *current.lock().unwrap() = None;
                        }
                        drop(capture.take());
                        last_frame = None;
                        capture_has_frame = false;
                        recovery.rebuilt();
                        capture_stage = "create";
                        let next = Capture::new_with_profile(id, profile)?;
                        // Do not silently capture another monitor after an enumeration/layout change.
                        let expected = worker_live
                            .displays
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|d| d.id == id)
                            .cloned();
                        if expected.is_none_or(|d| {
                            d.name != next.display().name
                                || d.x != next.display().x
                                || d.y != next.display().y
                                || d.width != next.display().width
                                || d.height != next.display().height
                        }) {
                            capture_stage = "layout";
                            return Err(farsail_windows::Error::CaptureReset(
                                "display layout changed; waiting for the selected screen's original layout".into(),
                            ));
                        }
                        capture = Some(next);
                        last_id = id;
                        last_profile = profile;
                        last_revision = revision;
                    }
                    sequence += 1;
                    capture_stage = "frame";
                    let capture = capture.as_mut().unwrap();
                    capture.next_frame(layout.load(Ordering::SeqCst), sequence)
                })();
                if !alive.load(Ordering::SeqCst)
                    || !client.hosting_enabled()
                    || !worker_live.session.is_open_now()
                {
                    break;
                }
                match result {
                    Ok(Some(mut frame)) => {
                        if recovery.timed_out(std::time::Instant::now()) {
                            end_capture(
                                &worker_live,
                                &trace,
                                &worker_failed,
                                "recovery_timeout",
                                &format!(
                                    "capture recovery timed out before a fresh frame arrived; last error: {}",
                                    last_reset.as_deref().unwrap_or("capture reset")
                                ),
                            );
                            break;
                        }
                        frame.meta.layout = activate_capture(
                            &current,
                            &layout,
                            capture.as_ref().unwrap().display(),
                        );
                        capture_has_frame = true;
                        recovery.frame(std::time::Instant::now());
                        match frame.to_wire() {
                            Ok(bytes) => {
                                if !alive.load(Ordering::SeqCst)
                                    || !client.hosting_enabled()
                                    || !worker_live.session.is_open_now()
                                {
                                    break;
                                }
                                tx.send_replace(Some(bytes));
                                last_frame = Some(frame);
                                last_emit = std::time::Instant::now();
                            }
                            Err(e) => {
                                end_capture(
                                    &worker_live,
                                    &trace,
                                    &worker_failed,
                                    "wire",
                                    &e.to_string(),
                                );
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        if capture_has_frame {
                            // No new JPEG is normal on a static desktop, but only
                            // after this exact capturer has delivered a fresh frame.
                            recovery.poll(std::time::Instant::now());
                        }
                        if last_emit.elapsed() >= Duration::from_secs(1)
                            && let Some(frame) = last_frame.as_mut()
                        {
                            frame.meta.sequence = sequence;
                            frame.meta.captured_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map_or(0, |time| time.as_millis() as u64);
                            if let Ok(bytes) = frame.to_wire() {
                                tx.send_replace(Some(bytes));
                                last_emit = std::time::Instant::now();
                            }
                        }
                    }
                    Err(e) => {
                        *current.lock().unwrap() = None;
                        drop(capture.take());
                        capture_has_frame = false;
                        last_frame = None;
                        tx.send_replace(None);
                        // Release held input while coordinates are invalid; no stale frame/geometry reuse.
                        if let Err(input_error) = worker_live.input.lock().unwrap().release_all() {
                            trace.record(json!({"at_ms":trace_time_ms(),"event":"capture_input_cleanup_failed","session":worker_live.session.id(),"host":true,"stage":capture_stage,"detail":input_error.to_string().chars().take(512).collect::<String>(),"capture_detail":e.to_string().chars().take(512).collect::<String>()}));
                            *error.lock().unwrap() =
                                Some(format!("input cleanup incomplete: {input_error}"));
                            worker_live.session.close_with_reason("input_failed");
                            break;
                        }
                        if matches!(e, farsail_windows::Error::CaptureReset(_)) {
                            last_reset = Some(e.to_string().chars().take(512).collect::<String>());
                            if let Some(delay) = recovery.retry(std::time::Instant::now()) {
                                trace.record(json!({"at_ms":trace_time_ms(),"event":"capture_reset","session":worker_live.session.id(),"host":true,"stage":capture_stage,"retry_ms":delay.as_millis(),"detail":last_reset}));
                                if !wait_capture_retry(delay, || {
                                    alive.load(Ordering::SeqCst)
                                        && client.hosting_enabled()
                                        && worker_live.session.is_open_now()
                                }) {
                                    break;
                                }
                                continue;
                            }
                        }
                        end_capture(
                            &worker_live,
                            &trace,
                            &worker_failed,
                            capture_stage,
                            &e.to_string(),
                        );
                        break;
                    }
                }
                std::thread::sleep(
                    Duration::from_nanos(1_000_000_000 / 30)
                        .saturating_sub(frame_started.elapsed()),
                );
            }
        });
        let sender = tokio::spawn(send_media(
            live.session.clone(),
            live.alive.clone(),
            live.video_profile.clone(),
            rx,
            ack_rx,
            live.video_demand.subscribe(),
        ));
        let mut input_order = InputOrder::default();
        let mut input_window = std::time::Instant::now();
        let mut input_count = 0u32;
        let mut move_count = 0u32;
        let mut mouse_recovery = MouseRecovery::default();
        let mut input_recovery = InputRecovery::default();
        let mut pending_auto = None;
        let mut last_recovery_hint: Option<std::time::Instant> = None;
        loop {
            if !live.alive.load(Ordering::SeqCst)
                || !self.client.hosting_enabled()
                || !live.session.is_open().await
            {
                break;
            }
            if live.session.permission() == RemotePermission::Control
                && live.input_state.lock().unwrap().blocked
            {
                let hint = {
                    let mut sink = live.input.lock().unwrap();
                    let now = std::time::Instant::now();
                    if let Some(candidate) = input_recovery.prepare(
                        foreground_window(),
                        now,
                        || {
                            live.alive.load(Ordering::SeqCst)
                                && self.client.hosting_enabled()
                                && live.session.is_open_now()
                        },
                        input_context_ready,
                        || sink.release_all(),
                    ) {
                        let state = live.input_state.lock().unwrap();
                        pending_auto = Some((state.generation, candidate));
                        if last_recovery_hint
                            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
                        {
                            last_recovery_hint = Some(now);
                            Some((state.packet(), recovery_packet(b"FSU1", state.generation)))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                // The hint does not unblock control. The viewer acknowledges
                // through its existing ordered input queue, after older gestures.
                if let Some((pause, hint)) = hint
                    && (live
                        .session
                        .send(Frame {
                            channel: Channel::Control,
                            bytes: pause,
                        })
                        .await
                        .is_err()
                        || live
                            .session
                            .send(Frame {
                                channel: Channel::Control,
                                bytes: hint,
                            })
                            .await
                            .is_err())
                {
                    break;
                }
            }
            {
                let incoming = if input_order.pending.is_empty() {
                    live.session.receive().await
                } else {
                    match tokio::time::timeout_at(
                        input_order.deadline.unwrap(),
                        live.session.receive(),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            live.session.close_with_reason("input_sequence");
                            break;
                        }
                    }
                };
                let frame = match incoming {
                    Ok(f) => f,
                    Err(farsail_transport::Error::Timeout) => continue,
                    Err(_) => break,
                };
                if frame.channel == Channel::File {
                    if ClipboardPacket::is_packet(&frame.bytes) {
                        self.clipboard_packet(&live, &frame.bytes, Some(input_order.last))
                            .await;
                    } else {
                        self.files.route_control(live.session.id(), frame);
                    }
                    continue;
                }
                if frame.channel == Channel::Media
                    && let Some(next) = StreamDemand::parse(&frame.bytes)
                {
                    live.video_demand
                        .send_if_modified(|current| current.advance(next));
                } else if frame.channel == Channel::Media
                    && frame.bytes.len() == 8
                    && &frame.bytes[..4] == b"FSS1"
                {
                    let id = u32::from_be_bytes(frame.bytes[4..8].try_into().unwrap());
                    if live.displays.lock().unwrap().iter().any(|d| d.id == id) {
                        live.selected.store(id, Ordering::SeqCst);
                    }
                } else if frame.channel == Channel::Media
                    && VideoProfile::parse(&frame.bytes, b"FSQ1").is_some()
                {
                    let request = VideoProfile::parse(&frame.bytes, b"FSQ1").unwrap();
                    let applied = {
                        let mut profile = live.video_profile.lock().unwrap();
                        if request.generation > profile.generation {
                            *profile = request;
                        }
                        *profile
                    };
                    let _ = live
                        .session
                        .send(Frame {
                            channel: Channel::Media,
                            bytes: applied.packet(b"FSP1"),
                        })
                        .await;
                } else if frame.channel == Channel::Media
                    && frame.bytes.len() == 12
                    && &frame.bytes[..4] == b"FSA1"
                {
                    let sequence = u64::from_be_bytes(frame.bytes[4..12].try_into().unwrap());
                    ack_tx.send_if_modified(|confirmed| {
                        if sequence > *confirmed {
                            *confirmed = sequence;
                            true
                        } else {
                            false
                        }
                    });
                } else if frame.channel == Channel::Control
                    && live.session.permission() == RemotePermission::Control
                    && frame.bytes.len() <= 1024
                    && frame.bytes.len() > 12
                    && &frame.bytes[..4] == b"FSI1"
                {
                    let seq = u64::from_be_bytes(frame.bytes[4..12].try_into().unwrap());
                    let ready = match input_order.push(seq, frame.bytes[12..].to_vec()) {
                        Ok(ready) => ready,
                        Err(()) => {
                            live.session.close_with_reason("input_sequence");
                            break;
                        }
                    };
                    for payload in ready {
                        if input_window.elapsed() >= Duration::from_secs(1) {
                            input_window = std::time::Instant::now();
                            input_count = 0;
                            move_count = 0;
                        }
                        input_count += 1;
                        if input_count > 240 {
                            live.session.close_with_reason("input_failed");
                            *live.error.lock().unwrap() =
                                Some("input rate exceeded; session stopped safely".into());
                            break;
                        }
                        if !live.alive.load(Ordering::SeqCst)
                            || !self.client.hosting_enabled()
                            || !live.session.is_open_now()
                        {
                            break;
                        }
                        let mut notice = None;
                        {
                            let mut sink = live.input.lock().unwrap();
                            if !live.alive.load(Ordering::SeqCst)
                                || !self.client.hosting_enabled()
                                || !live.session.is_open_now()
                            {
                                break;
                            }
                            if let Some(generation) = recovery_generation(&payload, b"FSR4") {
                                let mut state = live.input_state.lock().unwrap();
                                if state.blocked
                                    && state.generation == generation
                                    && let Some((pending_generation, candidate)) = pending_auto
                                    && pending_generation == generation
                                    && input_recovery.acknowledge(
                                        candidate,
                                        || {
                                            live.alive.load(Ordering::SeqCst)
                                                && self.client.hosting_enabled()
                                                && live.session.is_open_now()
                                        },
                                        input_context_ready,
                                        || sink.release_all(),
                                    )
                                {
                                    pending_auto = None;
                                    state.update(None);
                                    notice = Some(state.packet());
                                }
                            } else if &payload == b"FSR2" || &payload == b"FSR3" {
                                pending_auto = None;
                                let before = foreground_window();
                                let result = sink.release_all();
                                if result.is_ok() {
                                    input_recovery.clear();
                                } else {
                                    input_recovery.arm(before);
                                }
                                if &payload == b"FSR3" && result.is_ok() {
                                    // No reuse of stale geometry or held buttons. The worker
                                    // rebuilds even if the selected monitor/profile is unchanged.
                                    *live.current.lock().unwrap() = None;
                                    live.capture_revision.fetch_add(1, Ordering::SeqCst);
                                }
                                let mut state = live.input_state.lock().unwrap();
                                state.update(result.as_ref().err());
                                notice = Some(state.packet());
                            } else if &payload == b"FSR1" {
                                let before = foreground_window();
                                if let Err(e) = sink.release_all() {
                                    pending_auto = None;
                                    input_recovery.arm(before);
                                    let mut state = live.input_state.lock().unwrap();
                                    state.update(Some(&e));
                                    notice = Some(state.packet());
                                }
                            } else if let Ok(input) = serde_json::from_slice::<Input>(&payload) {
                                if live.input_state.lock().unwrap().blocked {
                                    continue;
                                }
                                if matches!(&input, Input::Move { .. }) {
                                    move_count += 1;
                                    if move_count > 120 {
                                        continue;
                                    }
                                }
                                let current = live.current.lock().unwrap().clone();
                                if current.is_none() {
                                    // Capture reset released held input. Wait for fresh pixels and
                                    // their new layout before applying keyboard or pointer input.
                                    continue;
                                }
                                let mouse = matches!(
                                    &input,
                                    Input::Move { .. }
                                        | Input::Button { down: true, .. }
                                        | Input::Wheel { .. }
                                );
                                let recoverable =
                                    recoverable_mouse(&input, live.selected.load(Ordering::SeqCst));
                                let before = foreground_window();
                                let result = sink.apply(
                                    input,
                                    current.as_ref().map(|x| &x.0),
                                    current.as_ref().map_or(0, |x| x.1),
                                );
                                if mouse
                                    && (result.is_ok()
                                        || matches!(&result, Err(farsail_windows::Error::Geometry)))
                                {
                                    notice =
                                        live.mouse_state.lock().unwrap().update(result.is_err());
                                    if recoverable
                                        && mouse_recovery
                                            .observe(result.is_err(), std::time::Instant::now())
                                    {
                                        match sink.release_all() {
                                            Ok(()) => {
                                                *live.current.lock().unwrap() = None;
                                                live.capture_revision
                                                    .fetch_add(1, Ordering::SeqCst);
                                            }
                                            Err(e) => {
                                                pending_auto = None;
                                                input_recovery.arm(before);
                                                let mut state = live.input_state.lock().unwrap();
                                                state.update(Some(&e));
                                                notice = Some(state.packet());
                                            }
                                        }
                                    }
                                }
                                if let Err(e) = result {
                                    if matches!(e, farsail_windows::Error::UnsupportedInput) {
                                        continue;
                                    }
                                    if !matches!(e, farsail_windows::Error::Geometry) {
                                        pending_auto = None;
                                        input_recovery.arm(before);
                                        let _ = sink.release_all();
                                        let mut state = live.input_state.lock().unwrap();
                                        state.update(Some(&e));
                                        notice = Some(state.packet());
                                    }
                                }
                            }
                        }
                        if let Some(bytes) = notice
                            && live
                                .session
                                .send(Frame {
                                    channel: Channel::Control,
                                    bytes,
                                })
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
        sender.abort();
        if capture_failed.load(Ordering::SeqCst) {
            live.session.close_with_reason("capture_failed");
            // This session failed, not the user's global permission. A fresh,
            // approved connection may retry capture without toggling sharing off/on.
        }
    }

    async fn drive_viewer_demand(&self, live: &Live) {
        let mut demand = live.video_demand.subscribe();
        let mut frames = live.frame.clone();
        let mut generation = 0u64;
        let mut sent_active = None;
        let mut probed_frame = None;
        loop {
            if !live.active() || !live.session.is_open_now() {
                break;
            }
            let requested = *demand.borrow_and_update();
            if sent_active != Some(requested.active) {
                generation += 1;
                let next = StreamDemand {
                    generation,
                    active: requested.active,
                };
                match live
                    .session
                    .send(Frame {
                        channel: Channel::Media,
                        bytes: next.packet(),
                    })
                    .await
                {
                    Ok(()) => sent_active = Some(requested.active),
                    Err(farsail_transport::Error::Timeout) => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    Err(_) => break,
                }
            }
            if !requested.active {
                if demand.changed().await.is_err() {
                    break;
                }
                continue;
            }
            let _ = frames.borrow_and_update();
            let last_frame = live.last_frame_ms.load(Ordering::Relaxed);
            // Once per stalled frame. A fresh frame or a new request wakes us
            // without repeatedly toggling a genuinely silent or paused peer.
            if probed_frame == Some(last_frame) {
                tokio::select! {
                    changed = frames.changed() => if changed.is_err() { break },
                    changed = demand.changed() => if changed.is_err() { break },
                }
                continue;
            }
            tokio::select! {
                changed = demand.changed() => { if changed.is_err() { break } continue; }
                _ = tokio::time::sleep(Duration::from_secs(6)) => (),
            }
            if !live.peer_android.load(Ordering::Relaxed)
                || live.last_frame_ms.load(Ordering::Relaxed) != last_frame
                || *demand.borrow() != requested
                || !live.viewer_demand.lock().unwrap().visible
                || !live.active()
                || !live.session.is_open_now()
            {
                continue;
            }
            // Some Android hosts close the whole connection after 15 s without
            // a JPEG ACK. A brief pause lets their sender discard stale frames.
            // Only the normal send path below can resume, using current demand.
            self.trace_session(live, "video_recovery_probe", Some("no_new_frame"));
            probed_frame = Some(last_frame);
            generation += 1;
            let pause = StreamDemand {
                generation,
                active: false,
            };
            match live
                .session
                .send(Frame {
                    channel: Channel::Media,
                    bytes: pause.packet(),
                })
                .await
            {
                Ok(()) | Err(farsail_transport::Error::Timeout) => sent_active = Some(false),
                Err(_) => break,
            }
            tokio::select! {
                _ = live.session.wait_closed() => break,
                changed = demand.changed() => if changed.is_err() { break },
                _ = tokio::time::sleep(Duration::from_millis(450)) => (),
            }
        }
    }

    async fn run_viewer(self: &Arc<Self>, live: Arc<Live>, sender: watch::Sender<Option<Vec<u8>>>) {
        let mut last_sequence = 0;
        let mut demand_task: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            if !live.alive.load(Ordering::SeqCst) || !live.session.is_open().await {
                break;
            }
            let frame = match live.session.receive().await {
                Ok(f) => f,
                Err(farsail_transport::Error::Timeout) => continue,
                Err(_) => break,
            };
            if frame.channel == Channel::File {
                if ClipboardPacket::is_packet(&frame.bytes) {
                    self.clipboard_packet(&live, &frame.bytes, None).await;
                } else {
                    self.files.route_control(live.session.id(), frame);
                }
                continue;
            }
            if frame.channel == Channel::Media && frame.bytes == b"FSH1android" {
                live.peer_android.store(true, Ordering::SeqCst);
                continue;
            }
            if frame.channel == Channel::Media
                && frame.bytes == b"FSFC1"
                && live.session.permission() == RemotePermission::Control
            {
                live.file_supported.store(true, Ordering::SeqCst);
                continue;
            }
            if frame.channel == Channel::Control
                && live.session.permission() == RemotePermission::Control
            {
                live.input_state.lock().unwrap().accept(&frame.bytes);
                live.mouse_state.lock().unwrap().accept(&frame.bytes);
                let recovery = live.input_state.lock().unwrap().recovery_hint(&frame.bytes);
                if let Some(generation) = recovery
                    && live
                        .auto_resume_sending
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    let owner = self.clone();
                    let live = live.clone();
                    // Do not hold up screen ACKs while the ordered input send
                    // lock drains earlier commands. Repeated hints are bounded.
                    tokio::spawn(async move {
                        let _ = owner
                            .input(
                                live.session.id(),
                                Some(json!({"kind":"resume_auto","generation":generation})),
                                None,
                            )
                            .await;
                        live.auto_resume_sending.store(false, Ordering::SeqCst);
                    });
                }
                continue;
            }
            if frame.channel != Channel::Media {
                continue;
            }
            if frame.bytes == b"FSW0" {
                if !live.demand_supported.swap(true, Ordering::SeqCst) {
                    let live = live.clone();
                    let owner = self.clone();
                    demand_task = Some(tokio::spawn(async move {
                        owner.drive_viewer_demand(&live).await;
                    }));
                }
            } else if frame.bytes.len() == 5
                && frame.bytes.starts_with(b"FSV1")
                && frame.bytes[4] <= 3
            {
                live.video_max_profile
                    .store(u32::from(frame.bytes[4]), Ordering::SeqCst);
            } else if frame.bytes == b"FSZ0" {
                live.viewport_supported.store(true, Ordering::SeqCst);
            } else if let Some(applied) = ViewportRequest::parse(&frame.bytes, b"FSZ2") {
                let mut profile = live.video_profile.lock().unwrap();
                if live.viewport_supported.load(Ordering::SeqCst)
                    && applied.generation >= profile.generation
                    && applied.generation <= live.video_request.load(Ordering::SeqCst)
                {
                    *profile = VideoProfile {
                        profile: 2,
                        generation: applied.generation,
                    };
                    live.viewport_edge
                        .store(u32::from(applied.edge), Ordering::SeqCst);
                    live.video_supported.store(true, Ordering::SeqCst);
                }
            } else if let Some(applied) = VideoProfile::parse(&frame.bytes, b"FSP1") {
                let mut profile = live.video_profile.lock().unwrap();
                if applied.generation >= profile.generation
                    && applied.generation <= live.video_request.load(Ordering::SeqCst)
                {
                    *profile = applied;
                    live.viewport_edge.store(0, Ordering::SeqCst);
                    live.video_supported.store(true, Ordering::SeqCst);
                }
            } else if frame.bytes.starts_with(b"FSL1") {
                if let Ok(list) = serde_json::from_slice::<Vec<Display>>(&frame.bytes[4..]) {
                    *live.displays.lock().unwrap() = list;
                    self.trace_session(&live, "displays", None);
                }
            } else if let Ok(image) = JpegFrame::from_wire(&frame.bytes) {
                live.frame_width.store(image.meta.width, Ordering::Relaxed);
                live.frame_height
                    .store(image.meta.height, Ordering::Relaxed);
                live.frame_bytes
                    .store(frame.bytes.len() as u64, Ordering::Relaxed);
                live.received_frames.fetch_add(1, Ordering::Relaxed);
                live.received_bytes
                    .fetch_add(frame.bytes.len() as u64, Ordering::Relaxed);
                if image.meta.sequence > last_sequence {
                    last_sequence = image.meta.sequence;
                    sender.send_modify(|value| {
                        *value = Some(frame.bytes);
                        live.accepted_frames.fetch_add(1, Ordering::Relaxed);
                        live.last_frame_ms.store(trace_time_ms(), Ordering::Relaxed);
                    });
                }
                let mut ack = b"FSA1".to_vec();
                ack.extend_from_slice(&last_sequence.to_be_bytes());
                let acknowledged = live
                    .session
                    .send(Frame {
                        channel: Channel::Media,
                        bytes: ack,
                    })
                    .await;
                if let Err(error) = acknowledged {
                    let timed_out = matches!(error, farsail_transport::Error::Timeout);
                    self.trace_session(
                        &live,
                        "ack_failed",
                        Some(if timed_out {
                            "timeout"
                        } else {
                            "transport_error"
                        }),
                    );
                    if timed_out && live.session.is_open_now() {
                        // Keep receiving so the next valid frame can acknowledge
                        // the latest cumulative sequence on this same session.
                        continue;
                    }
                    break;
                }
            }
        }
        if let Some(task) = demand_task {
            task.abort();
        }
    }

    pub async fn visibility(&self, id: &str, generation: u64, active: bool) {
        let live = self.sessions.lock().await.get(id).cloned();
        if let Some(live) = live
            && !live.host
        {
            let mut demand = live.viewer_demand.lock().unwrap();
            if generation > demand.generation {
                demand.generation = generation;
                if demand.visible && !active {
                    live.stream_stall.lock().unwrap().visible_stall_since = None;
                }
                demand.visible = active;
                live.publish_viewer_demand(&demand);
            }
        }
    }

    pub async fn check_file_control(&self, id: &str) -> Result<(), String> {
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("远程会话已结束。")?;
        if live.host
            || live.session.permission() != RemotePermission::Control
            || !live.active()
            || !live.session.is_open_now()
            || live.input_state.lock().unwrap().blocked
        {
            return Err("当前会话不能粘贴文件，请恢复远程控制后重试。".into());
        }
        if !live.file_supported.load(Ordering::SeqCst) {
            return Err("对方暂不支持远控文件粘贴，请更新两端客户端。".into());
        }
        if self.files.status(Some(id))?["state"] != "connected" {
            return Err("文件通道已结束，请重新连接。".into());
        }
        Ok(())
    }

    async fn clipboard_exchange(&self, live: &Live, packet: ClipboardPacket) -> Result<(), String> {
        let serial = packet.serial();
        let (tx, rx) = tokio::sync::oneshot::channel();
        *live.clipboard_reply.lock().unwrap() = Some((serial, tx));
        let result = async {
            live.session.send(Frame { channel: Channel::File, bytes: packet.encode() }).await.map_err(|_| "文件粘贴连接中断。")?;
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(15), rx) => result.map_err(|_| "远程文件粘贴超时，请重试。")?.map_err(|_| "文件粘贴已取消。")?,
                _ = live.session.wait_closed() => Err("远程会话已结束。".into()),
            }
        }.await;
        live.clipboard_reply.lock().unwrap().take();
        result
    }

    pub async fn paste_paths(
        &self,
        id: &str,
        paths: Vec<std::path::PathBuf>,
    ) -> Result<(), String> {
        self.check_file_control(id).await?;
        if paths.is_empty() || paths.len() > farsail_windows::clipboard::MAX_FILES {
            return Err("一次请选择 1 至 32 个普通文件。".into());
        }
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("远程会话已结束。")?;
        let _gate = live
            .clipboard_gate
            .try_lock()
            .map_err(|_| "正在传输文件，请稍候。")?;
        self.check_file_control(id).await?;
        let prepared = live.clipboard_serial.fetch_add(1, Ordering::SeqCst) + 1;
        let after = {
            let _guard = live.send_lock.lock().await;
            live.send_sequence.load(Ordering::SeqCst)
        };
        self.clipboard_exchange(
            &live,
            ClipboardPacket::Prepare {
                serial: prepared,
                after,
            },
        )
        .await?;
        let mut ids = Vec::new();
        for path in paths {
            self.check_file_control(id).await?;
            let transfer = self.files.send_path_id(id, path).await?;
            self.files.wait_sent(id, &transfer).await?;
            ids.push(transfer);
        }
        self.check_file_control(id).await?;
        let serial = live.clipboard_serial.fetch_add(1, Ordering::SeqCst) + 1;
        self.clipboard_exchange(
            &live,
            ClipboardPacket::Paste {
                serial,
                prepared,
                ids,
            },
        )
        .await
    }

    async fn clipboard_packet(&self, live: &Arc<Live>, bytes: &[u8], input_sequence: Option<u64>) {
        if live.session.permission() != RemotePermission::Control {
            return;
        }
        let Ok(packet) = ClipboardPacket::decode(bytes) else {
            return;
        };
        if let ClipboardPacket::Result { serial, error } = packet {
            if !live.host {
                let mut pending = live.clipboard_reply.lock().unwrap();
                if pending
                    .as_ref()
                    .is_some_and(|(expected, _)| *expected == serial)
                    && let Some((_, reply)) = pending.take()
                {
                    let _ = reply.send(error.map_or(Ok(()), Err));
                }
            }
            return;
        }
        if !live.host {
            return;
        }
        let serial = packet.serial();
        let result = if !live.active()
            || !live.session.is_open_now()
            || !self.client.hosting_enabled()
            || !self.client.files_enabled()
            || live.input_state.lock().unwrap().blocked
        {
            Err("远程控制已暂停或授权已结束。".into())
        } else {
            match packet {
                ClipboardPacket::Prepare { serial, after } => {
                    live.clipboard_target.lock().unwrap().take();
                    if input_sequence != Some(after) {
                        let _ = live
                            .session
                            .send(Frame {
                                channel: Channel::File,
                                bytes: ClipboardPacket::Result {
                                    serial,
                                    error: Some("正在同步远程按键，请稍后重新粘贴。".into()),
                                }
                                .encode(),
                            })
                            .await;
                        return;
                    }
                    match foreground_window().filter(|w| input_context_ready(*w)) {
                        Some(target) => match live.input.lock().unwrap().release_all() {
                            Ok(()) => {
                                *live.clipboard_target.lock().unwrap() = Some((serial, target));
                                Ok(())
                            }
                            Err(_) => Err("无法松开远程按键，请恢复控制后重试。".into()),
                        },
                        None => Err("请先在远程电脑打开目标文件夹。".into()),
                    }
                }
                ClipboardPacket::Paste { prepared, ids, .. } => {
                    let target = live
                        .clipboard_target
                        .lock()
                        .unwrap()
                        .take()
                        .filter(|(serial, _)| *serial == prepared);
                    match (target, self.files.received_paths(live.session.id(), &ids)) {
                        (Some((_, target)), Ok(paths)) => {
                            let live = live.clone();
                            let client = self.client.clone();
                            tokio::task::spawn_blocking(move || {
                                let mut sink = live.input.lock().unwrap();
                                if !live.active() || !live.session.is_open_now() || !client.hosting_enabled() || !client.files_enabled() || live.input_state.lock().unwrap().blocked || foreground_window() != Some(target) || !input_context_ready(target) {
                                    return Err("目标窗口已变化或控制已暂停，请回到目标文件夹后重新粘贴。".into());
                                }
                                sink.release_all().map_err(|_| "无法松开远程按键。")?;
                                farsail_windows::clipboard::write_files(&paths)?;
                                if !live.session.is_open_now() || !client.hosting_enabled() || !client.files_enabled() || foreground_window() != Some(target) || !input_context_ready(target) {
                                    return Err("远程目标或授权已变化，文件已传入剪贴板，请在远端手动粘贴。".into());
                                }
                                let result = [(0xa2, true), (0x56, true), (0x56, false), (0xa2, false)].into_iter().try_for_each(|(vk, down)| sink.apply(Input::Key { vk, down, repeat: false }, None, 0).map_err(|_| "无法执行远程粘贴，请在远端手动粘贴。".to_owned()));
                                let cleanup = sink.release_all().map_err(|_| "无法松开远程按键，请恢复控制。".to_owned());
                                result.and(cleanup)
                            }).await.unwrap_or_else(|_| Err("远程文件粘贴失败。".into()))
                        }
                        (_, Err(error)) => Err(error),
                        _ => Err("粘贴目标已失效，请重新粘贴。".into()),
                    }
                }
                ClipboardPacket::Result { .. } => unreachable!(),
            }
        };
        let _ = live
            .session
            .send(Frame {
                channel: Channel::File,
                bytes: ClipboardPacket::Result {
                    serial,
                    error: result.err(),
                }
                .encode(),
            })
            .await;
    }

    pub async fn status(&self, id: &str) -> Result<Value, String> {
        let live = self.sessions.lock().await.get(id).cloned();
        let Some(live) = live else {
            if let Ok(Some(session)) = self.client.transport_session(id).await
                && session.is_open().await
            {
                return Ok(
                    json!({"id":id,"state":"connecting","permission":session.permission(),"displays":[],"error":null}),
                );
            }
            return self
                .finished
                .lock()
                .await
                .get(id)
                .cloned()
                .ok_or("remote session not active".into());
        };
        if !live.alive.load(Ordering::SeqCst) || !live.session.is_open().await {
            return Ok(live.closed_status());
        }
        let (path, rtt) = live.session.path();
        let now = trace_time_ms();
        if !live.host && live.peer_android.load(Ordering::Relaxed) {
            let demand = live.viewer_demand.lock().unwrap();
            let last = live.last_frame_ms.load(Ordering::Relaxed);
            let mut stall = live.stream_stall.lock().unwrap();
            let slow_path_stalled = stall.observe(now, last, demand.visible, rtt);
            let visible_stalled = stall.visible_video_stalled(tokio::time::Instant::now(), demand.visible);
            if (slow_path_stalled || visible_stalled)
                && live.active()
                && live.session.is_open_now()
                && live.last_frame_ms.load(Ordering::Relaxed) == last
            {
                self.trace_session(&live, "video_recovery_timeout", Some(if visible_stalled {
                    "visible_without_new_frame"
                } else {
                    "slow_path_without_new_frame"
                }));
                live.session.close_with_reason("stalled_peer_stream");
            }
        }
        if !live.session.is_open_now() {
            return Ok(live.closed_status());
        }
        let previous = live.last_trace_ms.load(Ordering::Relaxed);
        if now.saturating_sub(previous) >= 5000
            && live
                .last_trace_ms
                .compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.trace_session(&live, "status", None);
        }
        let discovery = self.client.transport_discovery_state(path).await;
        let profile = *live.video_profile.lock().unwrap();
        Ok(
            json!({"id":id,"state":path,"platform":if live.peer_android.load(Ordering::SeqCst) { "android" } else { "desktop" },"rtt_ms":rtt,"discovery":discovery,"permission":live.session.permission(),"sharing":live.host,"verification_code":live.session.verification_code().map_err(|e|e.to_string())?,"displays":*live.displays.lock().unwrap(),"error":*live.error.lock().unwrap(),"input":*live.input_state.lock().unwrap(),"mouse":*live.mouse_state.lock().unwrap(),"files":{"supported":live.file_supported.load(Ordering::SeqCst),"status":self.files.status(Some(id)).ok()},"video":{"profile":profile.profile,"generation":profile.generation,"supported":live.video_supported.load(Ordering::SeqCst),"max_profile":live.video_max_profile.load(Ordering::SeqCst),"viewport_supported":live.viewport_supported.load(Ordering::SeqCst),"viewport_edge":live.viewport_edge.load(Ordering::SeqCst)}}),
        )
    }
    pub async fn next_frame(&self, id: &str, after: u64) -> Result<Vec<u8>, String> {
        let live = self.sessions.lock().await.get(id).cloned();
        let Some(live) = live else {
            if let Ok(Some(session)) = self.client.transport_session(id).await
                && session.is_open().await
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
                return Ok(Vec::new());
            }
            return Err("会话已结束，画面与输入已停止".into());
        };
        if !live.alive.load(Ordering::SeqCst) || !live.session.is_open().await {
            return Err("会话已结束，画面与输入已停止".into());
        }
        let mut receiver = live.frame.clone();
        for _ in 0..2 {
            if let Some(bytes) = receiver.borrow_and_update().as_ref()
                && let Ok(frame) = JpegFrame::from_wire(bytes)
                && frame.meta.sequence > after
            {
                live.delivered_frames.fetch_add(1, Ordering::Relaxed);
                return Ok(bytes.clone());
            }
            match tokio::time::timeout(Duration::from_millis(450), receiver.changed()).await {
                Ok(Ok(())) => (),
                Ok(Err(_)) => return Err("会话已结束，画面与输入已停止".into()),
                Err(_) => break,
            }
        }
        Ok(Vec::new())
    }

    pub async fn select(&self, id: &str, display: u32) -> Result<(), String> {
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("remote session not active")?;
        if live.host
            || !live
                .displays
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.id == display)
        {
            return Err("display unavailable".into());
        }
        let mut bytes = b"FSS1".to_vec();
        bytes.extend_from_slice(&display.to_be_bytes());
        live.session
            .send(Frame {
                channel: Channel::Media,
                bytes,
            })
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn profile(&self, id: &str, profile: u8) -> Result<u64, String> {
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("remote session not active")?;
        if live.host
            || u32::from(profile) > live.video_max_profile.load(Ordering::SeqCst)
            || !live.video_supported.load(Ordering::SeqCst)
        {
            return Err("被控端需更新到支持高清切换的版本".into());
        }
        let _guard = live.send_lock.lock().await;
        let generation = live.video_request.fetch_add(1, Ordering::SeqCst) + 1;
        live.session
            .send(Frame {
                channel: Channel::Media,
                bytes: VideoProfile {
                    profile,
                    generation,
                }
                .packet(b"FSQ1"),
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(generation)
    }
    pub async fn viewport(&self, id: &str, edge: u16) -> Result<u64, String> {
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("remote session not active")?;
        if live.host
            || !live.viewport_supported.load(Ordering::SeqCst)
            || !ViewportRequest::valid_edge(edge)
        {
            return Err("被控端不支持此窗口分辨率".into());
        }
        let _guard = live.send_lock.lock().await;
        let generation = live.video_request.fetch_add(1, Ordering::SeqCst) + 1;
        live.session
            .send(Frame {
                channel: Channel::Media,
                bytes: ViewportRequest { generation, edge }.packet(b"FSZ1"),
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(generation)
    }
    pub async fn input(
        &self,
        id: &str,
        value: Option<Value>,
        observed: Option<u64>,
    ) -> Result<(), String> {
        let live = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("remote session not active")?;
        if live.host || live.session.permission() != RemotePermission::Control {
            return Err("control permission required".into());
        }
        let is_move = value
            .as_ref()
            .is_some_and(|v| v.get("kind").and_then(Value::as_str) == Some("move"));
        let resume = value.as_ref().and_then(Value::as_object).is_some_and(|v| {
            v.len() == 1 && v.get("kind").and_then(Value::as_str) == Some("resume_control")
        });
        let recover_mouse = value.as_ref().and_then(Value::as_object).is_some_and(|v| {
            v.len() == 1 && v.get("kind").and_then(Value::as_str) == Some("resume_mouse")
        });
        let auto_resume = value.as_ref().and_then(Value::as_object).and_then(|v| {
            (v.len() == 2 && v.get("kind").and_then(Value::as_str) == Some("resume_auto"))
                .then(|| v.get("generation").and_then(Value::as_u64))
                .flatten()
        });
        let payload = if let Some(generation) = auto_resume {
            recovery_packet(b"FSR4", generation)
        } else if recover_mouse {
            b"FSR3".to_vec()
        } else if resume {
            b"FSR2".to_vec()
        } else if let Some(value) = value {
            let input: Input = serde_json::from_value(value).map_err(|_| "invalid input")?;
            serde_json::to_vec(&input).unwrap()
        } else {
            b"FSR1".to_vec()
        };
        if payload.len() + 12 > 1024 {
            return Err("input too large".into());
        }
        // Pointer motion is coalescible. Button transitions and control resets
        // must survive a transient burst without consuming a sequence early.
        let (_permit, send_guard) = if is_move {
            let Ok(guard) = Arc::clone(&live.send_lock).try_lock_owned() else {
                return Ok(());
            };
            let Ok(permit) = live.send_permits.try_acquire() else {
                return Ok(());
            };
            (permit, guard)
        } else {
            let permit = match live.send_permits.try_acquire() {
                Ok(permit) => permit,
                Err(_) => {
                    // A numbered event must not be dropped. Allow a brief burst
                    // to drain before assigning its number, bounding both the
                    // number of waiters and the age of accumulated input.
                    let overflow = |detail| {
                        self.trace.input_send_failed(&live, detail);
                        if matches!(detail, "queue_wait_timeout" | "queue_waiters_full")
                            && live.session.close_for_input_queue_timeout()
                        {
                            "input queue full; session stopped".to_string()
                        } else {
                            live.session.close();
                            "会话已结束，输入已停止".to_string()
                        }
                    };
                    let _waiting = live.input_waiters.try_acquire()
                        .map_err(|_| overflow("queue_waiters_full"))?;
                    tokio::time::timeout(Duration::from_millis(500), live.send_permits.acquire())
                        .await
                        .map_err(|_| overflow("queue_wait_timeout"))?
                        .map_err(|_| overflow("queue_closed"))?
                }
            };
            (permit, Arc::clone(&live.send_lock).lock_owned().await)
        };
        if !live.alive.load(Ordering::SeqCst) || !live.session.is_open().await {
            return Err("会话已结束，输入已停止".into());
        }
        {
            let state = live.input_state.lock().unwrap();
            if let Some(generation) = auto_resume {
                if !state.blocked || state.generation != generation {
                    return Ok(());
                }
            } else if !state.allows_input(&payload, observed) {
                return Ok(());
            }
        }
        // From this point on, cancelling a UI or bridge request must not abandon
        // its input number or unlock the stream halfway through transmission.
        let sender = Arc::clone(&live);
        let trace = self.trace.clone();
        tokio::spawn(async move {
            let _guard = send_guard;
            let mut bytes = b"FSI1".to_vec();
            let seq = sender.send_sequence.load(Ordering::SeqCst).wrapping_add(1);
            bytes.extend_from_slice(&seq.to_be_bytes());
            bytes.extend_from_slice(&payload);
            sender.session.send(Frame { channel: Channel::Control, bytes }).await.map_err(|e| {
                use farsail_transport::Error;
                trace.input_send_failed(&sender, match &e {
                    Error::Timeout => "transport_timeout",
                    Error::Closed => "transport_closed",
                    Error::Denied => "transport_denied",
                    Error::Io(_) => "transport_io",
                    Error::Frame => "invalid_frame",
                    Error::CoordinatorUnavailable => "coordinator_unavailable",
                });
                sender.session.close();
                e.to_string()
            })?;
            sender.send_sequence.store(seq, Ordering::SeqCst);
            Ok::<(), String>(())
        }).await.map_err(|e| {
            self.trace.input_send_failed(&live, "send_task_ended");
            live.session.close();
            e.to_string()
        })?
    }
    pub async fn stop(&self, id: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(live) = sessions.get(id) {
            live.session.close_with_reason("stopped");
            live.alive.store(false, Ordering::SeqCst);
            if let Err(e) = live.input.lock().unwrap().release_all() {
                *live.error.lock().unwrap() = Some(format!("input cleanup incomplete: {e}"));
            }
            self.remember_closed(id, live.closed_status()).await;
            sessions.remove(id);
        }
        drop(sessions);
        let _ = self.client.close_transport_session(id).await;
    }

    async fn remember_closed(&self, id: &str, status: Value) {
        let mut finished = self.finished.lock().await;
        if finished.len() >= 32 && !finished.contains_key(id)
            && let Some(old) = finished.keys().next().cloned()
        {
            finished.remove(&old);
        }
        finished.insert(id.into(), status);
    }
    pub async fn stop_hosts(&self) {
        let ids: Vec<_> = self
            .sessions
            .lock()
            .await
            .iter()
            .filter(|(_, s)| s.host)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.stop(&id).await;
        }
    }
    pub async fn has_active_sessions(&self) -> bool {
        self.sessions.lock().await.values().any(|s| s.active())
    }
    pub async fn begin_update(&self) -> bool {
        let sessions = self.sessions.lock().await;
        if sessions.values().any(|s| s.active()) {
            return false;
        }
        self.updating.store(true, Ordering::SeqCst);
        true
    }
    pub fn is_updating(&self) -> bool {
        self.updating.load(Ordering::SeqCst)
    }
    pub fn finish_update(&self) {
        self.updating.store(false, Ordering::SeqCst);
    }
    pub async fn stop_all(&self) {
        let ids: Vec<_> = self.sessions.lock().await.keys().cloned().collect();
        for id in ids {
            self.stop(&id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_android_stall_recovers_on_a_healthy_path_even_without_a_first_frame() {
        let start = tokio::time::Instant::now();
        for last_frame in [0, 1_000] {
            let mut stall = StreamStall::default();
            for elapsed in [0, 5, 10, 15, 18] {
                assert!(!stall.observe(1_200 + elapsed * 1_000, last_frame, true, Some(14)));
                assert_eq!(
                    stall.visible_video_stalled(start + Duration::from_secs(elapsed), true),
                    elapsed == 18,
                );
            }
            assert!(!stall.visible_video_stalled(start + Duration::from_secs(20), false));
            assert!(!stall.visible_video_stalled(start + Duration::from_secs(40), true));
            stall.observe(42_000, 41_999, true, Some(14));
            assert!(!stall.visible_video_stalled(start + Duration::from_secs(57), true));
            assert!(!stall.visible_video_stalled(start + Duration::from_secs(58), true));
        }
    }

    #[test]
    fn intermittent_demand_detects_a_stall_before_peer_close() {
        // Sample offsets are relative to the last delivered frame.
        for poll_ms in [750u64, 5_000] {
            let mut stall = StreamStall::default();
            let last = 1_000;
            let observations = [(3_000, true, 90), (8_000, true, 90), (13_000, true, 1493),
                (19_000, false, 1845), (24_000, true, 2219), (29_000, true, 2394),
                (34_000, true, 3217)];
            let mut detected_at = None;
            let mut dt = 0;
            while dt <= 35_000 {
                if let Some((_, demand, rtt)) = observations.iter().rev().find(|(t, _, _)| *t <= dt) {
                    let now = last + dt;
                    stall.observe(now, last, *demand, Some(*rtt));
                    if stall.stalled(now, last) {
                        detected_at = Some(dt);
                        break;
                    }
                }
                dt += poll_ms;
            }
            assert!(detected_at.is_some_and(|dt| dt < 38_978), "{poll_ms} ms polling");
            assert_eq!(stall.close_reason("session_ended", true, last+38_978, last), "stalled_peer_stream");
            assert_eq!(stall.close_reason("session_ended", false, last+38_978, last), "session_ended");
            for explicit in ["stopped", "authorization_failed", "input_sequence", "invalid_media_ack", "renewal_failed"] {
                assert_eq!(stall.close_reason(explicit, true, last+38_978, last), explicit);
            }
            assert!(!stall.stalled(last+38_978, last+36_000), "a fresh frame cleared the stall");
            assert!(!stall.stalled(last+60_000, last), "old network measurements cannot authorize recovery");
        }
    }

    #[test]
    fn increasing_rtt_detects_a_stall_while_the_original_connection_is_still_open() {
        let mut stall = StreamStall::default();
        let last = 1_000;
        // Frame age, outstanding video demand and round-trip time, in milliseconds.
        for (age, demand, rtt, expected) in [
            (3_368, true, 90, false), (8_632, true, 90, false),
            (13_863, true, 1_493, false), (19_115, false, 1_845, false),
            (24_364, true, 2_219, false), (29_617, true, 2_394, false),
            (34_864, true, 3_217, true),
        ] {
            let now = last + age;
            stall.observe(now, last, demand, Some(rtt));
            assert_eq!(stall.stalled(now, last), expected, "frame age {age}");
        }
    }

    #[test]
    fn short_interrupted_stream_requires_peer_close_and_link_evidence() {
        // Video demand resumes while the direct route's RTT is still high.
        let last = 10_000;
        let samples = [(4_530,true,124), (9_776,false,1_542), (15_031,true,2_169)];
        let simulate = |idle: bool, healthy: bool| {
            let mut stall = StreamStall::default();
            for (dt, requested, rtt) in samples {
                assert!(!stall.observe(last+dt, last, requested && !idle, Some(if healthy {100} else {rtt})));
            }
            stall
        };
        let mut stall = simulate(false,false);
        let end = last+17_938;
        assert_eq!(stall.close_reason("session_ended",true,end,last), "stalled_peer_stream");
        assert_eq!(stall.close_reason("session_ended",false,end,last), "session_ended");
        for reason in ["authorization_failed","renewal_failed","stopped","input_sequence"] {
            assert_eq!(stall.close_reason(reason,true,end,last), reason);
        }
        assert_eq!(simulate(true,false).close_reason("session_ended",true,end,last), "session_ended");
        assert_eq!(simulate(false,true).close_reason("session_ended",true,end,last), "session_ended");
        assert_eq!(stall.close_reason("session_ended",true,end+15_000,last), "session_ended");
        stall.observe(end-500,end-600,true,Some(2_169));
        assert_eq!(stall.close_reason("session_ended",true,end,end-600), "session_ended");
    }

    #[test]
    fn static_idle_or_newly_requested_video_is_not_sustained_link_failure() {
        let mut stall = StreamStall::default();
        for t in [20_000, 25_000, 30_000, 35_000] {
            stall.observe(t, 1_000, false, Some(3600));
            assert!(!stall.stalled(t, 1_000));
        }
        stall.observe(39_000, 1_000, true, Some(3600));
        assert!(!stall.stalled(39_000, 1_000));
        for t in [44_000, 49_000, 54_000] {
            stall.observe(t, 1_000, true, Some(80));
            assert!(!stall.stalled(t, 1_000));
        }
    }
    #[test]
    fn capture_retry_wait_checks_cancellation_during_backoff_and_before_deadline() {
        let checks = AtomicU32::new(0);
        assert!(!wait_capture_retry(Duration::from_secs(1), || {
            checks.fetch_add(1, Ordering::SeqCst) == 0
        }));
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        // A stop/revocation must win even if the requested delay already ended.
        assert!(!wait_capture_retry(Duration::ZERO, || false));
        assert!(wait_capture_retry(Duration::ZERO, || true));
    }
    fn synthetic_display(id: u32) -> Display {
        Display {
            id,
            name: "synthetic".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            dpi: 144,
            rotation: 0,
        }
    }
    #[test]
    fn quality_recreation_does_not_invalidate_mouse_coordinates() {
        let current = StdMutex::new(None);
        let layout = AtomicU64::new(100);
        let display = synthetic_display(1);
        let initial = activate_capture(&current, &layout, &display);
        // Capture profiles change encoded size, not the normalized physical desktop.
        for _profile in [0, 1, 2, 3, 1, 0] {
            assert_eq!(activate_capture(&current, &layout, &display), initial);
            assert_eq!(current.lock().unwrap().as_ref().unwrap().1, initial);
        }
    }
    #[test]
    fn persistent_mouse_geometry_failure_refreshes_once_without_replaying_input() {
        let mut recovery = MouseRecovery::default();
        let start = std::time::Instant::now();
        assert!(!recovery.observe(true, start));
        assert!(!recovery.observe(true, start + Duration::from_millis(300)));
        assert!(recovery.observe(true, start + Duration::from_millis(600)));
        assert!(
            !recovery.observe(true, start + Duration::from_secs(60)),
            "same failed streak must not keep rebuilding capture"
        );
        assert!(!recovery.observe(false, start + Duration::from_secs(61)));
        assert!(!recovery.observe(true, start + Duration::from_secs(62)));
        assert!(!recovery.observe(true, start + Duration::from_millis(62300)));
        assert!(recovery.observe(true, start + Duration::from_millis(62600)));
    }
    #[test]
    fn transient_failure_and_invalid_coordinates_cannot_trigger_refresh_storm() {
        let start = std::time::Instant::now();
        let mut recovery = MouseRecovery::default();
        for n in 0..10 {
            assert!(!recovery.observe(true, start + Duration::from_secs(n)));
            assert!(!recovery.observe(false, start + Duration::from_secs(n)));
        }
        assert!(!recoverable_mouse(
            &Input::Move {
                display: 2,
                layout: 7,
                x: 0.5,
                y: 0.5
            },
            1
        ));
        assert!(!recoverable_mouse(
            &Input::Move {
                display: 1,
                layout: 7,
                x: f64::NAN,
                y: 0.5
            },
            1
        ));
        assert!(!recoverable_mouse(
            &Input::Move {
                display: 1,
                layout: 7,
                x: 1.1,
                y: 0.5
            },
            1
        ));
        assert!(!recoverable_mouse(
            &Input::Key {
                vk: 65,
                down: true,
                repeat: false
            },
            1
        ));
        assert!(
            !recoverable_mouse(
                &Input::Button {
                    display: 1,
                    layout: 7,
                    x: 0.5,
                    y: 0.5,
                    button: farsail_windows::Button::Left,
                    down: false,
                },
                1
            ),
            "releasing an unowned/stale button does not prove that mouse positioning recovered"
        );
    }
    #[test]
    fn successful_mouse_position_does_not_bypass_refresh_cooldown() {
        let start = std::time::Instant::now();
        let mut recovery = MouseRecovery::default();
        recovery.observe(true, start);
        recovery.observe(true, start + Duration::from_millis(300));
        assert!(recovery.observe(true, start + Duration::from_millis(600)));
        recovery.observe(false, start + Duration::from_secs(1));
        for seconds in 2..=30 {
            assert!(!recovery.observe(true, start + Duration::from_secs(seconds)));
        }
        assert!(recovery.observe(true, start + Duration::from_secs(31)));
    }
    #[test]
    fn actual_display_change_and_explicit_reset_invalidate_old_coordinates() {
        let current = StdMutex::new(None);
        let layout = AtomicU64::new(100);
        let mut display = synthetic_display(1);
        let first = activate_capture(&current, &layout, &display);
        display.x = 0;
        assert!(activate_capture(&current, &layout, &display) > first);
        let second = layout.load(Ordering::SeqCst);
        display.id = 2;
        assert!(activate_capture(&current, &layout, &display) > second);
        let third = layout.load(Ordering::SeqCst);
        *current.lock().unwrap() = None;
        assert!(activate_capture(&current, &layout, &display) > third);
    }
    #[test]
    fn mouse_geometry_feedback_is_bounded_and_does_not_change_keyboard_permission() {
        let mut host = MouseState::default();
        let mut viewer = MouseState::default();
        let keyboard = InputState::default();
        let rejected = host.update(true).unwrap();
        assert_eq!(rejected.len(), 13);
        assert!(host.update(true).is_none());
        viewer.accept(&rejected);
        assert!(viewer.rejected);
        viewer.accept(&host.update(false).unwrap());
        viewer.accept(&rejected);
        assert!(!viewer.rejected);
        assert!(!keyboard.blocked);
        let generation = viewer.generation;
        viewer.accept(b"FSG1");
        let mut invalid = rejected;
        invalid[12] = 2;
        viewer.accept(&invalid);
        assert_eq!(viewer.generation, generation);
    }
    #[test]
    fn video_profile_wire_is_bounded_and_rejects_unknown_presets() {
        let profile = VideoProfile {
            generation: 17,
            profile: 0,
        };
        let request = profile.packet(b"FSQ1");
        let decoded = VideoProfile::parse(&request, b"FSQ1").unwrap();
        assert_eq!((decoded.generation, decoded.profile), (17, 0));
        assert!(VideoProfile::parse(&request, b"FSP1").is_none());
        let mut bad = request.clone();
        bad[12] = 3;
        assert_eq!(VideoProfile::parse(&bad, b"FSQ1").unwrap().profile, 3);
        bad[12] = 4;
        assert!(VideoProfile::parse(&bad, b"FSQ1").is_none());
        let mut oversized = request;
        oversized.push(0);
        assert!(VideoProfile::parse(&oversized, b"FSQ1").is_none());
    }

    #[tokio::test]
    async fn android_stalled_stream_recovers_once_and_hiding_cancels_resume() {
        async fn demand(peer: &Session, active: bool) -> StreamDemand {
            loop {
                let frame = match peer.receive().await {
                    Ok(frame) => frame,
                    Err(farsail_transport::Error::Timeout) => continue,
                    Err(e) => panic!("test connection ended: {e}"),
                };
                if let Some(request) = StreamDemand::parse(&frame.bytes)
                    && request.active == active
                {
                    return request;
                }
            }
        }
        let (source, peer, _viewer, _host) = media_pair(163).await;
        let directory = tempfile::tempdir().unwrap();
        let store = farsail_client::WindowsStore::new(directory.path().into()).unwrap();
        let client = Arc::new(NativeClient::new(Arc::new(store)).unwrap());
        let runtime = RemoteRuntime::new(client.clone(), NativeFiles::new(client));
        runtime.attach(source.clone(), false).await;
        for bytes in [b"FSH1android".as_slice(), b"FSW0"] {
            peer.send(Frame {
                channel: Channel::Media,
                bytes: bytes.to_vec(),
            })
            .await
            .unwrap();
        }
        let first = tokio::time::timeout(Duration::from_secs(2), demand(&peer, true))
            .await
            .unwrap();
        let pause = tokio::time::timeout(Duration::from_secs(8), demand(&peer, false))
            .await
            .unwrap();
        let resume = tokio::time::timeout(Duration::from_secs(2), demand(&peer, true))
            .await
            .unwrap();
        assert!(first.generation < pause.generation && pause.generation < resume.generation);
        assert!(
            tokio::time::timeout(Duration::from_millis(6500), demand(&peer, false))
                .await
                .is_err()
        );
        peer.send(Frame {
            channel: Channel::Media,
            bytes: synthetic_media(1),
        })
        .await
        .unwrap();
        let second_pause = tokio::time::timeout(Duration::from_secs(8), demand(&peer, false))
            .await
            .unwrap();
        assert!(second_pause.generation > resume.generation);
        runtime.visibility(source.id(), 10, false).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), demand(&peer, true))
                .await
                .is_err()
        );
        assert!(source.is_open_now() && peer.is_open_now());
        source.close();
    }

    #[tokio::test]
    async fn background_subscription_keeps_its_transport_without_sending_video() {
        let (source, target, _viewer, _host) = media_pair(117).await;
        let connection = source.stable_id();
        let (frames, rx) = watch::channel(None);
        let (acks, ack_rx) = watch::channel(0);
        let (demand, demand_rx) = watch::channel(StreamDemand {
            generation: 1,
            active: false,
        });
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            demand_rx,
        ));
        frames.send_replace(Some(synthetic_media(1)));
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(source.is_open_now() && target.is_open_now());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), source.receive())
                .await
                .is_err()
        );
        demand.send_replace(StreamDemand {
            generation: 2,
            active: true,
        });
        frames.send_replace(Some(synthetic_media(2)));
        let frame = tokio::time::timeout(Duration::from_secs(1), source.receive())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(JpegFrame::from_wire(&frame.bytes).unwrap().meta.sequence, 2);
        acks.send_replace(2);
        assert_eq!(source.stable_id(), connection);
        alive.store(false, Ordering::SeqCst);
        drop(frames);
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn frozen_android_session_reopens_for_same_peer_and_delivers_new_frames() {
        let (source, peer, viewer_endpoint, host_endpoint) = media_pair(172).await;
        let (hidden, hidden_peer, _other_viewer, _other_host) =
            open_media_pair(174, "hidden-phone").await;
        let directory = tempfile::tempdir().unwrap();
        let store = farsail_client::WindowsStore::new(directory.path().into()).unwrap();
        let client = Arc::new(NativeClient::new(Arc::new(store)).unwrap());
        let runtime = RemoteRuntime::new(client.clone(), NativeFiles::new(client));
        for (viewer, host) in [(&source, &peer), (&hidden, &hidden_peer)] {
            runtime.attach(viewer.clone(), false).await;
            host.send(Frame { channel: Channel::Media, bytes: b"FSH1android".to_vec() }).await.unwrap();
            host.send(Frame { channel: Channel::Media, bytes: synthetic_media(7) }).await.unwrap();
            let bytes = runtime.next_frame(viewer.id(), 0).await.unwrap();
            assert_eq!(JpegFrame::from_wire(&bytes).unwrap().meta.sequence, 7);
        }
        runtime.visibility(hidden.id(), 10, false).await;
        // Retransmitted images must neither clear the stall nor replenish
        // the replacement session's automatic recovery budget.
        for _ in 0..2 {
            peer.send(Frame { channel: Channel::Media, bytes: synthetic_media(7) }).await.unwrap();
        }
        let stalled = tokio::time::timeout(Duration::from_secs(23), async {
            loop {
                let status = runtime.status(source.id()).await.unwrap();
                if status["state"] == "closed" {
                    break status;
                }
                assert_eq!(status["state"], "direct");
                assert_ne!(runtime.status(hidden.id()).await.unwrap()["state"], "closed");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }).await.expect("healthy transport must close when requested video stops");
        assert_eq!(stalled["reason"], "stalled_peer_stream");
        assert_eq!(stalled["retryable"], true);
        assert_eq!(stalled["accepted_frames"], 1);
        assert!(runtime.next_frame(source.id(), 0).await.is_err());
        assert!(hidden.is_open_now());

        let (fresh, fresh_peer) = connect_media_pair(&viewer_endpoint, &host_endpoint, "new-grant-for-same-phone").await;
        assert_ne!(fresh.id(), source.id());
        runtime.attach(fresh.clone(), false).await;
        fresh_peer.send(Frame { channel: Channel::Media, bytes: b"FSH1android".to_vec() }).await.unwrap();
        fresh_peer.send(Frame { channel: Channel::Media, bytes: synthetic_media(1) }).await.unwrap();
        let bytes = runtime.next_frame(fresh.id(), 0).await.unwrap();
        assert_eq!(JpegFrame::from_wire(&bytes).unwrap().meta.sequence, 1);
        assert_ne!(runtime.status(fresh.id()).await.unwrap()["state"], "closed");

        runtime.stop(fresh.id()).await;
        let stopped = runtime.status(fresh.id()).await.unwrap();
        assert_eq!(stopped["reason"], "stopped");
        assert_eq!(stopped["retryable"], false);
        assert!(hidden.is_open_now());
        hidden_peer.close_with_reason("authorization_failed");
        tokio::time::timeout(Duration::from_secs(3), hidden.wait_closed()).await.unwrap();
        let revoked = runtime.status(hidden.id()).await.unwrap();
        assert_eq!(revoked["reason"], "authorization_failed");
        assert_eq!(revoked["retryable"], false);
    }
    struct InputAuthority {
        source: iroh::EndpointId,
        target: iroh::EndpointId,
    }
    impl farsail_transport::Authority for InputAuthority {
        async fn inspect(
            &self,
            id: &str,
            _token: &str,
        ) -> farsail_transport::Result<farsail_transport::Claims> {
            let encode = |key: iroh::EndpointId| {
                key.as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            };
            Ok(farsail_transport::Claims {
                session_id: id.into(),
                permission: RemotePermission::Control,
                source_public_key: encode(self.source),
                target_public_key: encode(self.target),
                nonce: "ab".repeat(32),
                expires_in: 20,
                checked_at: std::time::Instant::now(),
            })
        }
        async fn issue(&self, _id: &str, _renew: bool) -> farsail_transport::Result<String> {
            Ok("synthetic-input-grant".into())
        }
    }
    async fn media_pair(
        key: u8,
    ) -> (
        Session,
        Session,
        farsail_transport::Transport,
        farsail_transport::Transport,
    ) {
        open_media_pair(key, "media-window-test").await
    }

    async fn open_media_pair(
        key: u8,
        id: &str,
    ) -> (Session, Session, farsail_transport::Transport, farsail_transport::Transport) {
        use farsail_transport::{Config, Transport};
        let viewer = Transport::bind([key; 32], Config::default()).await.unwrap();
        let host = Transport::bind([key + 1; 32], Config::default())
            .await
            .unwrap();
        let (source, target) = connect_media_pair(&viewer, &host, id).await;
        (source, target, viewer, host)
    }

    async fn connect_media_pair(
        viewer: &farsail_transport::Transport,
        host: &farsail_transport::Transport,
        id: &str,
    ) -> (Session, Session) {
        let authority = Arc::new(InputAuthority {
            source: viewer.id(),
            target: host.id(),
        });
        let accepting = tokio::spawn({
            let host = host.clone();
            let authority = authority.clone();
            async move { host.accept(authority).await.unwrap() }
        });
        let source = viewer
            .connect(
                host.addr(),
                id,
                RemotePermission::Control,
                authority,
            )
            .await
            .unwrap();
        (source, accepting.await.unwrap())
    }

    fn synthetic_media(sequence: u64) -> Vec<u8> {
        JpegFrame::encode_rgb(
            farsail_media::FrameMeta {
                monitor: 1,
                layout: 1,
                sequence,
                captured_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
                width: 64,
                height: 32,
                origin_x: 0,
                origin_y: 0,
            },
            &[127; 64 * 32 * 3],
            85,
        )
        .unwrap()
        .to_wire()
        .unwrap()
    }

    #[tokio::test]
    async fn capture_failure_survives_media_producer_cleanup_and_peer_close() {
        let (source, target, _viewer, _host) = media_pair(65).await;
        let (frames, rx) = watch::channel(None);
        let (_acks, ack_rx) = watch::channel(0);
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            watch::channel(StreamDemand::default()).1,
        ));
        target.close_with_reason("capture_failed");
        drop(frames);
        tokio::time::timeout(Duration::from_secs(1), sender)
            .await
            .unwrap()
            .unwrap();
        assert!(!alive.load(Ordering::SeqCst));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), source.receive())
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(source.end_reason(), "capture_failed");
        assert_eq!(target.end_reason(), "capture_failed");
        assert!(
            !retryable_end(source.end_reason()),
            "persistent capture failure must not start an endless chain of fresh sessions"
        );
        for reason in [
            "stopped",
            "input_failed",
            "authorization_failed",
            "session_ended",
        ] {
            assert!(!retryable_end(reason));
        }
        assert!(retryable_end("lease_expired"));
        assert!(retryable_end("renewal_failed"));
    }

    #[tokio::test]
    async fn media_pipeline_overlaps_ack_and_keeps_only_latest_waiting_frame() {
        let (source, target, _viewer, _host) = media_pair(53).await;
        let (frames, rx) = watch::channel(None);
        let (acks, ack_rx) = watch::channel(0);
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            watch::channel(StreamDemand::default()).1,
        ));
        let (received, mut viewer_frames) = tokio::sync::mpsc::channel(8);
        let reader = tokio::spawn(async move {
            while let Ok(frame) = source.receive().await {
                let image = JpegFrame::from_wire(&frame.bytes).unwrap();
                if received.send(image.meta.sequence).await.is_err() {
                    break;
                }
            }
        });
        for sequence in [1, 2] {
            frames.send_replace(Some(synthetic_media(sequence)));
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), viewer_frames.recv())
                    .await
                    .unwrap(),
                Some(sequence)
            );
        }
        // Neither frame has been ACKed. Producer updates must overwrite one
        // latest-frame slot, not queue additional JPEGs on the connection.
        for sequence in 3..=20 {
            frames.send_replace(Some(synthetic_media(sequence)));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(matches!(
            viewer_frames.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        acks.send_replace(2);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), viewer_frames.recv())
                .await
                .unwrap(),
            Some(20)
        );
        frames.send_replace(Some(synthetic_media(21)));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), viewer_frames.recv())
                .await
                .unwrap(),
            Some(21)
        );
        // A permanently stalled receiver must still terminate after the
        // existing three bounded ACK deadlines, rather than grow a send queue.
        tokio::time::timeout(Duration::from_secs(7), sender)
            .await
            .unwrap()
            .unwrap();
        assert!(!alive.load(Ordering::SeqCst));
        assert_eq!(target.end_reason(), "media_timeout");
        tokio::time::timeout(Duration::from_secs(1), reader)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn lost_two_frame_ack_window_recovers_on_the_same_connection() {
        let (source, target, _viewer, _host) = media_pair(71).await;
        let original = target.stable_id();
        let (frames, rx) = watch::channel(None);
        let (acks, ack_rx) = watch::channel(0);
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            watch::channel(StreamDemand::default()).1,
        ));
        for sequence in [1, 2] {
            frames.send_replace(Some(synthetic_media(sequence)));
            let frame = tokio::time::timeout(Duration::from_secs(1), source.receive())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                JpegFrame::from_wire(&frame.bytes).unwrap().meta.sequence,
                sequence
            );
            // Deliberately omit both ACKs, as when both receives are discarded.
        }
        let producer = tokio::spawn(async move {
            let mut sequence = 3;
            loop {
                frames.send_replace(Some(synthetic_media(sequence)));
                sequence += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let next = tokio::time::timeout(Duration::from_secs(4), source.receive())
            .await
            .unwrap()
            .unwrap();
        let fresh = JpegFrame::from_wire(&next.bytes).unwrap();
        assert!(fresh.meta.sequence > 2);
        acks.send_replace(fresh.meta.sequence);
        let next = tokio::time::timeout(Duration::from_secs(1), source.receive())
            .await
            .unwrap()
            .unwrap();
        assert!(JpegFrame::from_wire(&next.bytes).unwrap().meta.sequence > fresh.meta.sequence);
        assert!(alive.load(Ordering::SeqCst) && target.is_open_now());
        assert_eq!(target.stable_id(), original);
        producer.abort();
        sender.abort();
        source.close();
        target.close();
    }

    #[tokio::test]
    async fn single_unacknowledged_frame_expires_even_when_capture_stops_updating() {
        let (source, target, _viewer, _host) = media_pair(55).await;
        let (frames, rx) = watch::channel(None);
        let (_acks, ack_rx) = watch::channel(0);
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            watch::channel(StreamDemand::default()).1,
        ));
        frames.send_replace(Some(synthetic_media(1)));
        source.receive().await.unwrap();
        tokio::time::timeout(Duration::from_secs(7), sender)
            .await
            .unwrap()
            .unwrap();
        assert!(!alive.load(Ordering::SeqCst));
        assert_eq!(target.end_reason(), "media_timeout");
    }

    #[tokio::test]
    async fn unsent_media_ack_closes_without_spinning_or_sending_more_frames() {
        let (source, target, _viewer, _host) = media_pair(57).await;
        let (frames, rx) = watch::channel(None);
        let (acks, ack_rx) = watch::channel(0);
        let alive = Arc::new(AtomicBool::new(true));
        let sender = tokio::spawn(send_media(
            target.clone(),
            alive.clone(),
            Arc::new(StdMutex::new(VideoProfile::default())),
            rx,
            ack_rx,
            watch::channel(StreamDemand::default()).1,
        ));
        frames.send_replace(Some(synthetic_media(1)));
        source.receive().await.unwrap();
        acks.send_replace(999);
        tokio::time::timeout(Duration::from_secs(1), sender)
            .await
            .unwrap()
            .unwrap();
        assert!(!alive.load(Ordering::SeqCst));
        assert_eq!(target.end_reason(), "invalid_media_ack");
    }

    #[tokio::test]
    async fn input_burst_preserves_session_and_numbered_transitions() {
        let (source, peer, _viewer, _host) = media_pair(179).await;
        let directory = tempfile::tempdir().unwrap();
        let store = farsail_client::WindowsStore::new(directory.path().into()).unwrap();
        let client = Arc::new(NativeClient::new(Arc::new(store)).unwrap());
        let runtime = RemoteRuntime::new(client.clone(), NativeFiles::new(client));
        runtime.attach(source.clone(), false).await;
        let id = source.id();
        let live = runtime.sessions.lock().await.get(id).unwrap().clone();
        let generation = live.input_state.lock().unwrap().generation;
        let pos = serde_json::json!({"kind":"move","display":1,"layout":1,"x":0.2,"y":0.3});
        let button = |down, x| serde_json::json!({
            "kind":"button","button":"left","down":down,"display":1,"layout":1,"x":x,"y":0.3
        });

        // A hover that arrives while the existing queue is full carries no
        // button transition. It must not end a healthy session.
        let occupied = live.send_permits.acquire_many(32).await.unwrap();
        runtime.input(id, Some(pos.clone()), Some(generation)).await.unwrap();
        assert!(source.is_open_now());
        assert_eq!(live.send_sequence.load(Ordering::SeqCst), 0);
        // A non-coalescible press waits before obtaining a number. It is sent
        // once when the backlog drains.
        let down = runtime.input(id, Some(button(true, 0.1)), Some(generation));
        tokio::pin!(down);
        assert!(tokio::time::timeout(Duration::from_millis(15), &mut down).await.is_err());
        assert_eq!(live.send_sequence.load(Ordering::SeqCst), 0);
        drop(occupied);
        down.await.unwrap();
        let active_send = live.send_lock.lock().await;
        runtime.input(id, Some(pos.clone()), Some(generation)).await.unwrap();
        assert_eq!(live.send_sequence.load(Ordering::SeqCst), 1);
        drop(active_send);
        runtime.input(id, Some(pos.clone()), Some(generation)).await.unwrap();
        runtime.input(id, Some(button(false, 0.2)), Some(generation)).await.unwrap();
        let delivered = tokio::time::timeout(Duration::from_secs(3), async {
            let mut order = InputOrder::default();
            let mut received = Vec::new();
            while received.len() < 3 {
                let frame = peer.receive().await.unwrap();
                if frame.channel == Channel::Control && frame.bytes.starts_with(b"FSI1") {
                    let seq = u64::from_be_bytes(frame.bytes[4..12].try_into().unwrap());
                    for input in order.push(seq, frame.bytes[12..].to_vec()).unwrap() {
                        received.push(serde_json::from_slice::<Value>(&input).unwrap());
                    }
                }
            }
            received
        }).await.unwrap();
        assert_eq!(delivered, vec![button(true, 0.1), pos.clone(), button(false, 0.2)]);

        let active_send = live.send_lock.lock().await;
        let next = runtime.input(id, Some(button(true, 0.4)), Some(generation));
        tokio::pin!(next);
        assert!(tokio::time::timeout(Duration::from_millis(15), &mut next).await.is_err());
        live.input_state.lock().unwrap().update(None);
        drop(active_send);
        next.await.unwrap();
        assert_eq!(live.send_sequence.load(Ordering::SeqCst), 3);
        assert!(source.is_open_now());

        // Sustained saturation cannot silently discard a release. Record only
        // the cause of the shutdown, without serializing the input itself.
        let (trace, events) = std::sync::mpsc::sync_channel(32);
        *runtime.trace.0.lock().unwrap() = Some(trace);
        let _occupied = live.send_permits.acquire_many(32).await.unwrap();
        let result = runtime.input(id, None, None).await;
        assert_eq!(result.unwrap_err(), "input queue full; session stopped");
        assert!(!source.is_open_now());
        assert_eq!(live.closed_status()["reason"], "input_queue_timeout");
        assert_eq!(live.closed_status()["retryable"], true);
        assert_eq!(live.send_sequence.load(Ordering::SeqCst), 3);
        let event = events.try_iter().find(|e| e["event"] == "input_send_failed").unwrap();
        assert_eq!(event["detail"], "queue_wait_timeout");
        assert!(event.as_object().unwrap().keys().all(|key| matches!(
            key.as_str(), "at_ms" | "event" | "session" | "connection" | "host" | "detail"
        )));
    }

    #[tokio::test]
    async fn queue_timeout_classification_cannot_replace_peer_stop_or_revocation() {
        for reason in ["stopped", "authorization_failed", "input_sequence"] {
            let (source, peer, _viewer, _host) = media_pair(181).await;
            assert!(!peer.close_for_input_queue_timeout());
            assert!(peer.is_open_now());
            peer.close_with_reason(reason);
            tokio::time::timeout(Duration::from_secs(3), source.wait_closed()).await.unwrap();
            assert!(!source.close_for_input_queue_timeout());
            source.close();
            assert_eq!(source.end_reason(), reason);
            assert!(!retryable_end(source.end_reason()));
        }
    }

    #[tokio::test]
    async fn authenticated_input_pause_keeps_media_and_explicit_resume_available() {
        use farsail_transport::{Config, Transport};
        let viewer = Transport::bind([41; 32], Config::default()).await.unwrap();
        let host = Transport::bind([42; 32], Config::default()).await.unwrap();
        let authority = Arc::new(InputAuthority {
            source: viewer.id(),
            target: host.id(),
        });
        let accepting = tokio::spawn({
            let host = host.clone();
            let authority = authority.clone();
            async move { host.accept(authority).await.unwrap() }
        });
        let source = viewer
            .connect(
                host.addr(),
                "input-pause-test",
                RemotePermission::Control,
                authority,
            )
            .await
            .unwrap();
        let target = accepting.await.unwrap();
        let mut input = InputState::default();
        let mut received = InputState::default();
        input.update(Some(&farsail_windows::Error::Injection {
            inserted: 0,
            expected: 1,
            code: 0,
        }));
        target
            .send(Frame {
                channel: Channel::Control,
                bytes: input.packet(),
            })
            .await
            .unwrap();
        let report = source.receive().await.unwrap();
        received.accept(&report.bytes);
        assert!(received.blocked);
        assert!(source.is_open_now() && target.is_open_now());
        target
            .send(Frame {
                channel: Channel::Media,
                bytes: b"synthetic-screen-after-input-rejection".to_vec(),
            })
            .await
            .unwrap();
        assert_eq!(
            source.receive().await.unwrap().bytes,
            b"synthetic-screen-after-input-rejection"
        );
        source
            .send(Frame {
                channel: Channel::Control,
                bytes: b"FSR2".to_vec(),
            })
            .await
            .unwrap();
        assert_eq!(target.receive().await.unwrap().bytes, b"FSR2");
        input.update(None);
        target
            .send(Frame {
                channel: Channel::Control,
                bytes: input.packet(),
            })
            .await
            .unwrap();
        received.accept(&source.receive().await.unwrap().bytes);
        assert!(!received.blocked);
        source.close_with_reason("stopped");
        assert!(!source.is_open_now());
        target.close();
        viewer.close().await;
        host.close().await;
    }
    #[test]
    fn input_pause_and_explicit_resume_keep_diagnostics_bounded_and_ordered() {
        let mut host = InputState::default();
        let mut viewer = InputState::default();
        host.update(Some(&farsail_windows::Error::Injection {
            inserted: 0,
            expected: 1,
            code: 5,
        }));
        let blocked_packet = host.packet();
        assert!(blocked_packet.len() < 768);
        viewer.accept(&blocked_packet);
        assert!(viewer.blocked);
        assert!(viewer.message.as_ref().unwrap().contains("错误码 5"));
        host.update(None);
        viewer.accept(&host.packet());
        assert!(!viewer.blocked);
        viewer.accept(&blocked_packet);
        assert!(
            !viewer.blocked,
            "late pause must not overwrite explicit resume"
        );
        let generation = viewer.generation;
        viewer.accept(&[0; 769]);
        viewer.accept(b"FSB1{\"generation\":999,\"blocked\":false,\"message\":null,\"extra\":1}");
        assert_eq!(viewer.generation, generation);
    }
    #[test]
    fn frontend_gestures_cannot_cross_an_unobserved_pause_resume_generation() {
        let mut state = InputState::default();
        let observed_before_pause = Some(state.generation);
        assert!(state.allows_input(b"click", observed_before_pause));
        state.update(Some(&farsail_windows::Error::Injection {
            inserted: 0,
            expected: 1,
            code: 0,
        }));
        assert!(!state.allows_input(b"click", Some(state.generation)));
        state.update(None);
        // A queued JS promise may only enter IPC after native has resumed.
        assert!(!state.allows_input(b"old-click", observed_before_pause));
        assert!(!state.allows_input(b"untagged-click", None));
        assert!(state.allows_input(b"fresh-click", Some(state.generation)));
        assert!(state.allows_input(b"FSR1", None));
        assert!(state.allows_input(b"FSR2", None));
        assert!(state.allows_input(b"FSR3", None));
    }
    #[test]
    fn recovery_hint_requires_current_pause_and_exact_packet() {
        let mut state = InputState::default();
        state.update(Some(&farsail_windows::Error::Injection {
            inserted: 0,
            expected: 1,
            code: 0,
        }));
        let hint = recovery_packet(b"FSU1", state.generation);
        assert_eq!(state.recovery_hint(&hint), Some(state.generation));
        assert_eq!(
            state.recovery_hint(&recovery_packet(b"FSU1", state.generation + 1)),
            None
        );
        assert_eq!(
            state.recovery_hint(&recovery_packet(b"FSR4", state.generation)),
            None
        );
        assert_eq!(recovery_generation(&hint[..11], b"FSU1"), None);
        let mut oversized = hint.clone();
        oversized.push(0);
        assert_eq!(recovery_generation(&oversized, b"FSU1"), None);
        state.update(None);
        assert_eq!(state.recovery_hint(&hint), None);
        assert_eq!(
            state.recovery_hint(&recovery_packet(b"FSU1", state.generation)),
            None
        );
    }
    #[test]
    fn ordered_recovery_discards_delayed_old_gestures_before_acknowledgement() {
        use farsail_windows::ForegroundWindow;
        let now = std::time::Instant::now();
        let failed = ForegroundWindow {
            window: 1,
            process_id: 10,
        };
        let safe = ForegroundWindow {
            window: 2,
            process_id: 20,
        };
        let mut order = InputOrder::default();
        assert_eq!(order.push(1, b"failed-click".to_vec()).unwrap().len(), 1);
        let mut state = InputState::default();
        state.update(Some(&farsail_windows::Error::Injection {
            inserted: 0,
            expected: 1,
            code: 0,
        }));
        let mut recovery = InputRecovery::default();
        recovery.arm(Some(failed));
        assert_eq!(
            recovery.prepare(Some(safe), now, || true, |_| true, || Ok::<(), ()>(())),
            None
        );
        assert_eq!(
            recovery.prepare(
                Some(safe),
                now + Duration::from_secs(1),
                || true,
                |_| true,
                || Ok::<(), ()>(())
            ),
            Some(safe)
        );
        // seq3 down and seq4 ack arrive before delayed seq2. Preparation must
        // leave the pause intact until the ordered ack crosses this boundary.
        assert!(order.push(3, b"old-down".to_vec()).unwrap().is_empty());
        assert!(
            order
                .push(4, recovery_packet(b"FSR4", state.generation))
                .unwrap()
                .is_empty()
        );
        let mut applied = Vec::new();
        for payload in order.push(2, b"old-move".to_vec()).unwrap() {
            if let Some(generation) = recovery_generation(&payload, b"FSR4") {
                assert!(state.blocked && generation == state.generation);
                assert!(recovery.acknowledge(safe, || true, |_| true, || Ok::<(), ()>(())));
                state.update(None);
            } else if !state.blocked {
                applied.push(payload);
            }
        }
        assert!(
            applied.is_empty(),
            "old gestures cannot land on the new window"
        );
        assert!(!state.blocked);
        for payload in order.push(5, b"fresh-click".to_vec()).unwrap() {
            if !state.blocked {
                applied.push(payload);
            }
        }
        assert_eq!(applied, vec![b"fresh-click".to_vec()]);
    }
    #[test]
    fn reordered_input_is_applied_once_in_order_and_bounded() {
        let mut order = InputOrder::default();
        assert!(order.push(2, vec![2]).unwrap().is_empty());
        assert!(order.deadline.is_some());
        assert_eq!(order.push(1, vec![1]).unwrap(), vec![vec![1], vec![2]]);
        assert!(order.deadline.is_none());
        assert!(order.push(2, vec![2]).is_err());
        assert!(order.push(35, vec![35]).is_err());
    }
}
