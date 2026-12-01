use crate::remote::RemoteRuntime;
use farsail_client::NativeClient;
use farsail_core::RemotePermission;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::Manager;

const MAX_RECOVERY_ATTEMPTS: u32 = 3;

fn recovery_authorization_ended(error: &farsail_client::Error) -> bool {
    use farsail_client::Error;
    match error {
        Error::Http(401 | 403 | 404 | 410, _) | Error::SignedOut | Error::Unbound => true,
        Error::Invalid(message) => message == &farsail_transport::Error::Denied.to_string(),
        _ => false,
    }
}

fn recovery_read_can_retry(error: &farsail_client::Error) -> bool {
    matches!(error, farsail_client::Error::Network(_) | farsail_client::Error::Http(408 | 429 | 500..=599, _))
}

fn next_window_instance() -> String {
    static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
    NEXT_INSTANCE
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
            previous.checked_add(1)
        })
        .expect("viewer instance counter exhausted")
        .to_string()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RecoveryPhase {
    #[default]
    Idle,
    Backoff,
    Requesting,
    AwaitingApproval,
    Connecting,
    Connected,
    Failed,
    Cancelled,
}

#[derive(Default)]
struct RecoveryProgress {
    cycle: u64,
    phase: RecoveryPhase,
    attempt: u32,
    retry_at: Option<Instant>,
}

pub struct Binding {
    host: Mutex<String>,
    name: String,
    selected: AtomicBool,
    visibility_epoch: AtomicU64,
    minimized: AtomicBool,
    pub id: Mutex<String>,
    instance: String,
    opened: AtomicBool,
    coordinator: String,
    source: String,
    target: String,
    permission: RemotePermission,
    cancelled: AtomicBool,
    retrying: AtomicBool,
    attempts: AtomicU32,
    frameless_recoveries: AtomicU32,
    recovery_allowed: AtomicBool,
    progress: Mutex<RecoveryProgress>,
}
fn next_visibility_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}
impl Binding {
    fn host(&self) -> String {
        self.host.lock().unwrap().clone()
    }
    fn select(&self, selected: bool) {
        self.selected.store(selected, Ordering::SeqCst);
        self.visibility_epoch
            .store(next_visibility_epoch(), Ordering::SeqCst);
    }
    fn window_active(&self, native_exists: bool) -> bool {
        native_exists
            && self.opened.load(Ordering::SeqCst)
            && !self.cancelled.load(Ordering::SeqCst)
    }

    fn arm_manual_retry(&self, status: &Value) {
        if !self.cancelled.load(Ordering::SeqCst)
            && status["id"].as_str() == Some(self.id.lock().unwrap().as_str())
            && status["state"] == "closed"
            && matches!(
                status["reason"].as_str(),
                Some("capture_failed" | "renewal_failed" | "session_ended")
            )
        {
            // Explicit user action starts a new coordinator request for this binding.
            self.recovery_allowed.store(true, Ordering::SeqCst);
        }
    }

    fn matches_request(&self, id: &str, row: &Value, user: &Value) -> bool {
        user["id"].is_string()
            && row["requester_id"] == user["id"]
            && row["id"].as_str() == Some(id)
            && row["source_device_id"].as_str() == Some(&self.source)
            && row["target_device_id"].as_str() == Some(&self.target)
            && row["permission"].as_str() == Some(self.permission.as_str())
    }
    fn permits_fresh_request(&self, old: &str, row: &Value, user: &Value) -> bool {
        self.matches_request(old, row, user)
            && row["grant_expires_at"].is_string()
            && matches!(row["state"].as_str(), Some("approved" | "expired"))
    }
    fn recheck_prior_grant(status: &Value) -> bool {
        matches!(status["reason"].as_str(),
            Some("lease_expired" | "renewal_failed" | "stalled_peer_stream" | "input_queue_timeout" | "session_ended"))
    }
    fn same_client(&self, state: &Value) -> bool {
        state["signedIn"] == true
            && state["deviceId"].as_str() == Some(self.source.as_str())
            && state["server"].as_str() == Some(self.coordinator.as_str())
    }

    fn begin_recovery(&self, manual: bool, retryable: bool) -> Result<(), String> {
        let mut progress = self.progress.lock().unwrap();
        if self.cancelled.load(Ordering::SeqCst)
            || (manual && !self.recovery_allowed.load(Ordering::SeqCst))
            || (!manual && !retryable)
        {
            return Err("会话已结束，请手动发起新连接".into());
        }
        self.recovery_allowed.store(true, Ordering::SeqCst);
        self.attempts.store(0, Ordering::SeqCst);
        *progress = RecoveryProgress {
            cycle: progress.cycle.saturating_add(1),
            phase: RecoveryPhase::Backoff,
            attempt: 0,
            retry_at: None,
        };
        Ok(())
    }
    fn begin_automatic_recovery(&self, status: &Value) -> Result<(), String> {
        if Self::recheck_prior_grant(status)
            && matches!(self.progress.lock().unwrap().phase, RecoveryPhase::Failed | RecoveryPhase::Cancelled)
        {
            return Err("上次重新申请已结束，请从设备列表重新连接".into());
        }
        let retryable = status["retryable"] == true
            && matches!(
                status["reason"].as_str(),
                Some("network_timeout" | "media_timeout" | "lease_expired" | "renewal_failed" | "stalled_peer_stream" | "input_queue_timeout")
            );
        if retryable && status["reason"] == "stalled_peer_stream" {
            match status["accepted_frames"].as_u64() {
                Some(0 | 1) => {
                    self.frameless_recoveries
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                            (count < MAX_RECOVERY_ATTEMPTS).then_some(count + 1)
                        })
                        .map_err(|_| "多次重连仍未恢复画面，请从设备列表重新连接".to_owned())?;
                }
                Some(_) => self.frameless_recoveries.store(0, Ordering::SeqCst),
                None => {}
            }
        }
        self.begin_recovery(false, retryable)
    }
    fn begin_manual_recovery(&self, status: Result<&Value, &String>) -> Result<(), String> {
        if status.is_ok_and(|status| {
            status["state"] == "closed"
                && matches!(
                    status["reason"].as_str(),
                    Some("stopped" | "revoked" | "authorization_failed" | "input_failed" | "input_sequence" | "invalid_media_ack")
                )
        }) {
            return Err("原连接已主动结束或授权已失效，请从设备列表发起新连接".into());
        }
        if !self.recovery_allowed.load(Ordering::SeqCst) {
            self.arm_manual_retry(status.map_err(Clone::clone)?);
        }
        self.begin_recovery(true, false)
    }
    fn update_progress(
        &self,
        phase: RecoveryPhase,
        attempt: Option<u32>,
        retry_at: Option<Instant>,
    ) {
        let mut progress = self.progress.lock().unwrap();
        if self.cancelled.load(Ordering::SeqCst) {
            progress.phase = RecoveryPhase::Cancelled;
            progress.retry_at = None;
            return;
        }
        progress.phase = phase;
        if let Some(attempt) = attempt {
            progress.attempt = attempt;
        }
        progress.retry_at = retry_at;
    }
    fn next_attempt(&self, now: Instant) -> Option<Duration> {
        if self.cancelled.load(Ordering::SeqCst) {
            return None;
        }
        let attempt = self
            .attempts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |previous| {
                if previous < MAX_RECOVERY_ATTEMPTS {
                    Some(previous + 1)
                } else {
                    None
                }
            })
            .ok()?
            + 1;
        let delay = Duration::from_secs(u64::from(attempt) * 2);
        self.update_progress(RecoveryPhase::Backoff, Some(attempt), Some(now + delay));
        Some(delay)
    }
    fn set_phase(&self, phase: RecoveryPhase) {
        self.update_progress(phase, None, None);
    }
    fn finish_recovery(&self, connected: bool, exhausted: bool) {
        let mut progress = self.progress.lock().unwrap();
        self.retrying.store(false, Ordering::SeqCst);
        progress.retry_at = None;
        let cancelled = self.cancelled.load(Ordering::SeqCst);
        self.recovery_allowed
            .store(!cancelled && !connected && exhausted, Ordering::SeqCst);
        progress.phase = if cancelled {
            RecoveryPhase::Cancelled
        } else if connected {
            RecoveryPhase::Connected
        } else {
            RecoveryPhase::Failed
        };
    }
    fn cancel_recovery(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.set_phase(RecoveryPhase::Cancelled);
    }
    fn recovery_status(&self, now: Instant) -> Value {
        let progress = self.progress.lock().unwrap();
        let cancelled = self.cancelled.load(Ordering::SeqCst);
        json!({
            "cycle": progress.cycle,
            "phase": if cancelled { RecoveryPhase::Cancelled } else { progress.phase },
            "attempt": progress.attempt,
            "maxAttempts": MAX_RECOVERY_ATTEMPTS,
            "retryInMs": if cancelled { None } else { progress.retry_at.map(|deadline| deadline.saturating_duration_since(now).as_millis() as u64) },
            "manualRetryAllowed": !cancelled && !self.retrying.load(Ordering::SeqCst) && self.recovery_allowed.load(Ordering::SeqCst),
        })
    }
    async fn wait_cancelled(&self) {
        while !self.cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
#[derive(Default)]
pub struct Windows(
    pub Mutex<HashMap<String, Arc<Binding>>>,
    Mutex<HashSet<String>>,
);

// Work-area coordinates are logical, including negative origins on other monitors.
fn cascade_position(
    origin: (f64, f64),
    area: (f64, f64),
    size: (f64, f64),
    index: usize,
) -> (f64, f64) {
    let columns = (((area.0 - size.0 - 16.0).max(0.0) / 36.0).floor() as usize) + 1;
    let rows = (((area.1 - size.1 - 16.0).max(0.0) / 36.0).floor() as usize) + 1;
    (
        origin.0 + 8.0 + (index % columns) as f64 * 36.0,
        origin.1 + 8.0 + (index % rows) as f64 * 36.0,
    )
}

fn place_viewer(window: &tauri::WebviewWindow, index: usize) -> Result<(), String> {
    let Some(monitor) = window.current_monitor().map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let factor = monitor.scale_factor();
    let area = monitor.work_area();
    let origin = area.position.to_logical::<f64>(factor);
    let available = area.size.to_logical::<f64>(factor);
    let size = window
        .outer_size()
        .map_err(|e| e.to_string())?
        .to_logical::<f64>(factor);
    let (x, y) = cascade_position(
        (origin.x, origin.y),
        (available.width, available.height),
        (size.width, size.height),
        index,
    );
    window
        .set_position(tauri::LogicalPosition::new(x, y))
        .map_err(|e| e.to_string())
}

fn cascade_viewers(app: &tauri::AppHandle) -> Result<(), String> {
    let mut viewers: Vec<_> = app
        .state::<Windows>()
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, binding)| binding.window_active(true))
        .map(|(_, binding)| (binding.instance.parse::<u64>().unwrap_or(0), binding.host()))
        .collect();
    viewers.sort_by_key(|(instance, _)| *instance);
    let mut monitors = HashMap::new();
    let mut seen = HashSet::new();
    for (_, label) in viewers {
        if !seen.insert(label.clone()) {
            continue;
        }
        let Some(window) = app.get_webview_window(&label) else {
            continue;
        };
        let Some(monitor) = window.current_monitor().map_err(|e| e.to_string())? else {
            continue;
        };
        let origin = monitor.work_area().position;
        let index = monitors.entry((origin.x, origin.y)).or_insert(0usize);
        window.set_fullscreen(false).map_err(|e| e.to_string())?;
        window.unmaximize().map_err(|e| e.to_string())?;
        window.unminimize().map_err(|e| e.to_string())?;
        place_viewer(&window, *index)?;
        window.set_focus().map_err(|e| e.to_string())?;
        *index += 1;
    }
    Ok(())
}

#[tauri::command]
pub async fn viewer_window_action(
    window: tauri::WebviewWindow,
    action: String,
    landscape: Option<bool>,
    automatic: Option<bool>,
) -> Result<Value, String> {
    if action == "cascade" && (window.label() == "main" || window.label().starts_with("viewer-")) {
        cascade_viewers(window.app_handle())?;
        return Ok(json!({"fullscreen":window.is_fullscreen().map_err(|e|e.to_string())?}));
    }
    if !window.label().starts_with("viewer-") {
        return Err("不是查看窗口".into());
    }
    let result = match action.as_str() {
        "connect" => {
            let main = window
                .app_handle()
                .get_webview_window("main")
                .ok_or("主窗口不存在")?;
            main.eval("window.dispatchEvent(new Event('farsail:connect-device'))")
                .map_err(|e| e.to_string())?;
            main.show().map_err(|e| e.to_string())?;
            main.unminimize().map_err(|e| e.to_string())?;
            main.set_focus().map_err(|e| e.to_string())?;
            Ok(())
        }
        "phone_layout" => {
            // Window lifetime, rather than session lifetime: recovery, tab switches
            // and remote rotation must never override the user's chosen geometry.
            if automatic.unwrap_or(false)
                && !window
                    .state::<Windows>()
                    .1
                    .lock()
                    .unwrap()
                    .insert(window.label().to_owned())
            {
                return Ok(json!({"fullscreen":window.is_fullscreen().map_err(|e|e.to_string())?}));
            }
            let preferred = if landscape.unwrap_or(false) {
                (960.0_f64, 600.0_f64)
            } else {
                (440.0_f64, 900.0_f64)
            };
            let monitor = window.current_monitor().map_err(|e| e.to_string())?;
            let (width, height) = monitor
                .map(|m| {
                    let size = m.work_area().size.to_logical::<f64>(m.scale_factor());
                    (
                        preferred.0.min(size.width * 0.9),
                        preferred.1.min(size.height * 0.9),
                    )
                })
                .unwrap_or(preferred);
            window.unmaximize().map_err(|e| e.to_string())?;
            window
                .set_min_size(Some(tauri::LogicalSize::new(360.0, 420.0)))
                .map_err(|e| e.to_string())?;
            window
                .set_size(tauri::LogicalSize::new(width.max(360.0), height.max(420.0)))
                .map_err(|e| e.to_string())?;
            window
                .set_title("FarSail · 远程手机")
                .map_err(|e| e.to_string())?;
            let index = window
                .state::<Windows>()
                .0
                .lock()
                .unwrap()
                .get(window.label())
                .and_then(|binding| binding.instance.parse::<usize>().ok())
                .unwrap_or(1)
                .saturating_sub(1);
            place_viewer(&window, index)?;
            Ok(())
        }
        "minimize" => window.minimize(),
        "drag" => window.start_dragging(),
        "state" => Ok(()),
        "maximize" => {
            if window.is_maximized().map_err(|e| e.to_string())? {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }
        "fullscreen" => {
            let fullscreen = !window.is_fullscreen().map_err(|e| e.to_string())?;
            window
                .set_fullscreen(fullscreen)
                .map_err(|e| e.to_string())?;
            return Ok(json!({"fullscreen":fullscreen}));
        }
        "close" => window.close(),
        _ => return Err("invalid window action".into()),
    };
    result.map_err(|e| e.to_string())?;
    if action == "close" {
        return Ok(json!({}));
    }
    Ok(json!({"fullscreen":window.is_fullscreen().map_err(|e|e.to_string())?}))
}

pub fn main_only(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err("此窗口无权操作账号或设备".into())
    }
}
pub fn scoped(window: &tauri::WebviewWindow, id: &str) -> Result<(), String> {
    if window.label() == "main" {
        return Ok(());
    }
    let windows = window.state::<Windows>();
    let map = windows.0.lock().unwrap();
    scoped_binding(&map, window.label(), id)
}
fn scoped_binding(
    map: &HashMap<String, Arc<Binding>>,
    label: &str,
    id: &str,
) -> Result<(), String> {
    let binding = map
        .values()
        .find(|binding| binding.host() == label && *binding.id.lock().unwrap() == id)
        .ok_or("此窗口无权操作该会话")?;
    if binding.cancelled.load(Ordering::SeqCst) {
        return Err("此窗口无权操作该会话".into());
    }
    Ok(())
}
fn window_binding(
    window: &tauri::WebviewWindow,
    instance: Option<&str>,
) -> Result<Arc<Binding>, String> {
    let windows = window.state::<Windows>();
    let map = windows.0.lock().unwrap();
    let binding = if let Some(instance) = instance {
        map.values()
            .find(|binding| binding.host() == window.label() && binding.instance == instance)
    } else {
        map.get(window.label())
            .filter(|binding| binding.host() == window.label())
            .or_else(|| {
                map.values().find(|binding| {
                    binding.host() == window.label() && binding.selected.load(Ordering::SeqCst)
                })
            })
    };
    binding.cloned().ok_or("查看标签已关闭".into())
}

async fn sync_visibility(window: &tauri::WebviewWindow) {
    let minimized = window.is_minimized().unwrap_or(false);
    let snapshots: Vec<_> = {
        let windows = window.state::<Windows>();
        let map = windows.0.lock().unwrap();
        map.values()
            .filter(|b| b.host() == window.label())
            .map(|b| {
                if b.minimized.swap(minimized, Ordering::SeqCst) != minimized {
                    b.visibility_epoch
                        .store(next_visibility_epoch(), Ordering::SeqCst);
                }
                (
                    b.id.lock().unwrap().clone(),
                    b.visibility_epoch.load(Ordering::SeqCst),
                    b.selected.load(Ordering::SeqCst) && !minimized,
                )
            })
            .collect()
    };
    let remote = window.state::<Arc<RemoteRuntime>>().inner().clone();
    for (id, generation, active) in snapshots {
        remote.visibility(&id, generation, active).await;
    }
}

#[tauri::command]
pub async fn viewer_tabs(window: tauri::WebviewWindow) -> Result<Value, String> {
    if !window.label().starts_with("viewer-") {
        return Err("不是查看窗口".into());
    }
    sync_visibility(&window).await;
    let windows = window.state::<Windows>();
    let map = windows.0.lock().unwrap();
    let mut bindings: Vec<_> = map
        .values()
        .filter(|b| b.host() == window.label())
        .collect();
    bindings.sort_by_key(|b| b.instance.parse::<u64>().unwrap_or(0));
    Ok(json!(bindings.iter().map(|b| json!({"instance":b.instance,"id":*b.id.lock().unwrap(),"name":b.name,"selected":b.selected.load(Ordering::SeqCst)})).collect::<Vec<_>>()))
}
#[tauri::command]
pub async fn viewer_select_tab(
    window: tauri::WebviewWindow,
    instance: String,
) -> Result<(), String> {
    let binding = window_binding(&window, Some(&instance))?;
    {
        let windows = window.state::<Windows>();
        let map = windows.0.lock().unwrap();
        for b in map.values().filter(|b| b.host() == binding.host()) {
            b.select(b.instance == instance);
        }
    }
    sync_visibility(&window).await;
    Ok(())
}

fn detach_tab(map: &mut HashMap<String, Arc<Binding>>, binding: &Arc<Binding>) -> bool {
    let mut siblings: Vec<_> = map
        .values()
        .filter(|b| b.host() == binding.host())
        .cloned()
        .collect();
    siblings.sort_by_key(|b| b.instance.parse::<u64>().unwrap_or(0));
    let index = siblings.iter().position(|b| Arc::ptr_eq(b, binding));
    map.retain(|_, b| !Arc::ptr_eq(b, binding));
    siblings.retain(|b| !Arc::ptr_eq(b, binding));
    if binding.selected.load(Ordering::SeqCst)
        && let Some(index) = index
        && let Some(next) = siblings.get(index).or_else(|| siblings.last())
    {
        // Keep the user's place: prefer the tab to the right, then the left.
        next.select(true);
    }
    siblings.is_empty()
}

#[tauri::command]
pub async fn viewer_close_tab(
    window: tauri::WebviewWindow,
    instance: String,
) -> Result<(), String> {
    let binding = window_binding(&window, Some(&instance))?;
    // Cancel synchronously before any await; late approval cannot revive a tab.
    binding.cancel_recovery();
    let empty = {
        let windows = window.state::<Windows>();
        let mut map = windows.0.lock().unwrap();
        detach_tab(&mut map, &binding)
    };
    let id = binding.id.lock().unwrap().clone();
    let remote = window.state::<Arc<RemoteRuntime>>().inner().clone();
    let client = window.state::<Arc<NativeClient>>().inner().clone();
    if empty {
        window.close().map_err(|e| e.to_string())?;
    }
    remote.stop(&id).await;
    let _ = client.call("revoke_remote", json!({"id":id})).await;
    Ok(())
}

fn move_tab(
    map: &mut HashMap<String, Arc<Binding>>,
    binding: &Arc<Binding>,
    host: &str,
) -> Result<bool, String> {
    let key = map
        .iter()
        .find(|(_, b)| Arc::ptr_eq(b, binding))
        .map(|(key, _)| key.clone())
        .ok_or("查看标签已关闭")?;
    if binding.cancelled.load(Ordering::SeqCst) {
        return Err("查看标签已关闭".into());
    }
    let empty = detach_tab(map, binding);
    *binding.host.lock().unwrap() = host.to_owned();
    binding.select(true);
    map.insert(key, binding.clone());
    Ok(empty)
}

#[tauri::command]
pub async fn viewer_detach_tab(
    window: tauri::WebviewWindow,
    instance: String,
) -> Result<(), String> {
    let binding = window_binding(&window, Some(&instance))?;
    if binding.retrying.swap(true, Ordering::SeqCst) {
        return Err("连接正在恢复，请稍后再拆分窗口".into());
    }
    let result = async {
        let app = window.app_handle();
        let id = binding.id.lock().unwrap().clone();
        let remote = app.state::<Arc<RemoteRuntime>>().inner().clone();
        if binding.permission == RemotePermission::Control {
            // Release held buttons/keys before transferring the input owner.
            remote.input(&id, None, None).await?;
        }
        let size = window
            .inner_size()
            .map_err(|e| e.to_string())?
            .to_logical::<f64>(window.scale_factor().map_err(|e| e.to_string())?);
        let host = format!("viewer-detached-{}", next_window_instance());
        let (empty, previous) = {
            let windows = app.state::<Windows>();
            let mut map = windows.0.lock().unwrap();
            if binding.host() != window.label() {
                return Err("查看标签已移到其他窗口".into());
            }
            let previous: Vec<_> = map
                .values()
                .filter(|b| b.host() == window.label())
                .map(|b| (b.clone(), b.selected.load(Ordering::SeqCst)))
                .collect();
            (move_tab(&mut map, &binding, &host)?, previous)
        };
        let built = tauri::WebviewWindowBuilder::new(
            app,
            &host,
            tauri::WebviewUrl::App(format!("index.html?viewer={id}").into()),
        )
        .title(format!("FarSail · {}", binding.name))
        .inner_size(
            size.width.clamp(640.0, 1000.0),
            size.height.clamp(420.0, 720.0),
        )
        .min_inner_size(360.0, 420.0)
        .decorations(false)
        .maximized(false)
        .on_navigation(|url| {
            let origin = (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
                || (url.scheme() == "http" && url.host_str() == Some("tauri.localhost"))
                || (cfg!(debug_assertions)
                    && url.scheme() == "http"
                    && url.host_str() == Some("127.0.0.1")
                    && url.port() == Some(1420));
            origin && matches!(url.path(), "/" | "/index.html")
        })
        .build();
        let detached = match built {
            Ok(detached) => detached,
            Err(error) => {
                {
                    let windows = app.state::<Windows>();
                    let map = windows.0.lock().unwrap();
                    if map.values().any(|b| Arc::ptr_eq(b, &binding)) {
                        *binding.host.lock().unwrap() = window.label().to_owned();
                        for (b, selected) in previous {
                            b.select(selected);
                        }
                    }
                }
                sync_visibility(&window).await;
                return Err(error.to_string());
            }
        };
        if binding.cancelled.load(Ordering::SeqCst) {
            let _ = detached.close();
            return Err("查看连接已关闭".into());
        }
        // The Arc, session ID, lease and recovery state are preserved. Only
        // window ownership changes; closing the source cannot stop this stream.
        sync_visibility(&detached).await;
        sync_visibility(&window).await;
        let index = app
            .webview_windows()
            .keys()
            .filter(|label| label.starts_with("viewer-"))
            .count()
            .saturating_sub(1);
        let _ = place_viewer(&detached, index);
        detached.set_focus().map_err(|e| e.to_string())?;
        if empty {
            window.close().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    .await;
    binding.retrying.store(false, Ordering::SeqCst);
    result
}

fn focus_existing(
    app: &tauri::AppHandle,
    _label: &str,
    binding: &Binding,
) -> Result<String, String> {
    if !binding.opened.load(Ordering::SeqCst) {
        return Err("查看窗口正在打开，请稍后再试".into());
    }
    let viewer = app
        .get_webview_window(&binding.host())
        .ok_or("查看窗口已关闭")?;
    {
        let windows = app.state::<Windows>();
        for b in windows
            .0
            .lock()
            .unwrap()
            .values()
            .filter(|b| b.host() == binding.host())
        {
            b.select(b.instance == binding.instance);
        }
    }
    viewer.unminimize().map_err(|e| e.to_string())?;
    if !binding.window_active(true) {
        return Err("查看窗口正在关闭，请重新连接".into());
    }
    viewer.set_focus().map_err(|e| e.to_string())?;
    if !binding.window_active(app.get_webview_window(&binding.host()).is_some()) {
        return Err("查看窗口已关闭".into());
    }
    Ok(binding.instance.clone())
}

#[tauri::command]
pub fn viewer_window_active(
    window: tauri::WebviewWindow,
    instance: String,
) -> Result<bool, String> {
    main_only(&window)?;
    let app = window.app_handle();
    let windows = app.state::<Windows>();
    let tracked = {
        let map = windows.0.lock().unwrap();
        map.iter()
            .find(|(_, binding)| binding.instance == instance)
            .map(|(label, binding)| (label.clone(), binding.clone()))
    };
    Ok(tracked.is_some_and(|(_label, binding)| {
        binding.window_active(app.get_webview_window(&binding.host()).is_some())
    }))
}

#[tauri::command]
pub async fn viewer_open(
    window: tauri::WebviewWindow,
    id: String,
    separate: Option<bool>,
) -> Result<String, String> {
    main_only(&window)?;
    if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return Err("invalid session".into());
    }
    let app = window.app_handle();
    if app.state::<Arc<RemoteRuntime>>().is_updating() {
        return Err("正在安装更新，请稍后重新连接。".into());
    }
    let label = format!("viewer-{id}");
    let existing = app
        .state::<Windows>()
        .0
        .lock()
        .unwrap()
        .get(&label)
        .cloned();
    if let Some(binding) = existing {
        return focus_existing(app, &label, &binding);
    }
    let client = app.state::<Arc<NativeClient>>();
    let row = client
        .call("remote_status", json!({"id":id}))
        .await
        .map_err(|e| e.to_string())?;
    let state = client.public_state().await;
    if row["source_device_id"] != state["deviceId"] || row["state"] != "approved" {
        return Err("只能打开本机发起的有效会话".into());
    }
    let permission = match row["permission"].as_str() {
        Some("control") => RemotePermission::Control,
        Some("view") => RemotePermission::View,
        _ => return Err("不是屏幕会话".into()),
    };
    let host = if separate.unwrap_or(false) {
        None
    } else {
        let windows = app.state::<Windows>();
        let map = windows.0.lock().unwrap();
        map.values()
            .filter(|b| b.window_active(app.get_webview_window(&b.host()).is_some()))
            .min_by_key(|b| b.instance.parse::<u64>().unwrap_or(0))
            .map(|b| b.host())
    }
    .unwrap_or_else(|| label.clone());
    let devices = client.call("devices", json!({})).await.ok();
    let name = devices
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().find(|d| d["id"] == row["target_device_id"]))
        .and_then(|d| d["name"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "设备 {}",
                row["target_device_id"]
                    .as_str()
                    .unwrap_or("未知")
                    .chars()
                    .take(8)
                    .collect::<String>()
            )
        });
    let binding = Arc::new(Binding {
        host: Mutex::new(host.clone()),
        name,
        selected: AtomicBool::new(true),
        visibility_epoch: AtomicU64::new(next_visibility_epoch()),
        minimized: AtomicBool::new(false),
        id: Mutex::new(id.clone()),
        instance: next_window_instance(),
        opened: AtomicBool::new(false),
        coordinator: state["server"].as_str().ok_or("协调服务地址不可用")?.into(),
        source: row["source_device_id"]
            .as_str()
            .ok_or("source missing")?
            .into(),
        target: row["target_device_id"]
            .as_str()
            .ok_or("target missing")?
            .into(),
        permission,
        cancelled: AtomicBool::new(false),
        retrying: AtomicBool::new(false),
        attempts: AtomicU32::new(0),
        frameless_recoveries: AtomicU32::new(0),
        recovery_allowed: AtomicBool::new(false),
        progress: Mutex::new(RecoveryProgress::default()),
    });
    {
        let windows = app.state::<Windows>();
        let mut map = windows.0.lock().unwrap();
        if let Some(existing) = map.get(&label).cloned() {
            drop(map);
            return focus_existing(app, &label, &existing);
        }
        for b in map.values().filter(|b| b.host() == host) {
            b.select(false);
        }
        map.insert(label.clone(), binding.clone());
    }
    if host != label {
        binding.opened.store(true, Ordering::SeqCst);
        match focus_existing(app, &label, &binding) {
            Ok(instance) => return Ok(instance),
            Err(error) => {
                // The group can close while the target name is being loaded.
                // Never leave an invisible, unowned transport behind.
                binding.cancel_recovery();
                app.state::<Windows>()
                    .0
                    .lock()
                    .unwrap()
                    .retain(|_, b| !Arc::ptr_eq(b, &binding));
                app.state::<Arc<RemoteRuntime>>().stop(&id).await;
                return Err(error);
            }
        }
    }
    let monitor = window.current_monitor().map_err(|e| e.to_string())?;
    let (width, height) = monitor
        .as_ref()
        .map(|monitor| {
            let area = monitor
                .work_area()
                .size
                .to_logical::<f64>(monitor.scale_factor());
            (
                1000.0_f64.min((area.width - 96.0).max(640.0)),
                720.0_f64.min((area.height - 96.0).max(420.0)),
            )
        })
        .unwrap_or((1000.0, 720.0));
    let index = binding
        .instance
        .parse::<usize>()
        .unwrap_or(1)
        .saturating_sub(1);
    let position = monitor
        .as_ref()
        .map(|monitor| {
            let factor = monitor.scale_factor();
            let area = monitor.work_area();
            let origin = area.position.to_logical::<f64>(factor);
            let size = area.size.to_logical::<f64>(factor);
            cascade_position(
                (origin.x, origin.y),
                (size.width, size.height),
                (width, height),
                index,
            )
        })
        .unwrap_or((80.0, 80.0));
    let result = tauri::WebviewWindowBuilder::new(
        app,
        &label,
        tauri::WebviewUrl::App(format!("index.html?viewer={id}").into()),
    )
    .title("FarSail · 远程桌面")
    .inner_size(width, height)
    .position(position.0, position.1)
    .min_inner_size(640.0, 420.0)
    .maximized(false)
    .decorations(false)
    .on_navigation(|url| {
        let origin = (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
            || (url.scheme() == "http" && url.host_str() == Some("tauri.localhost"))
            || (cfg!(debug_assertions)
                && url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port() == Some(1420));
        origin && matches!(url.path(), "/" | "/index.html")
    })
    .build();
    if let Err(e) = result {
        {
            let windows = app.state::<Windows>();
            let mut map = windows.0.lock().unwrap();
            if map
                .get(&label)
                .is_some_and(|tracked| Arc::ptr_eq(tracked, &binding))
            {
                map.remove(&label);
            }
        }
        binding.cancel_recovery();
        app.state::<Arc<RemoteRuntime>>().stop(&id).await;
        return Err(e.to_string());
    }
    binding.opened.store(true, Ordering::SeqCst);
    // Creation succeeded even if the user immediately closed the new window.
    // The main page checks this instance before publishing its success notice.
    Ok(binding.instance.clone())
}

#[cfg(debug_assertions)]
pub fn smoke_setup(app: &tauri::AppHandle) -> tauri::Result<()> {
    if std::env::var_os("FARSAIL_VIEWER_SMOKE").is_none() {
        return Ok(());
    }
    let id = "00000000-0000-0000-0000-000000000001";
    let binding = Arc::new(Binding {
        host: Mutex::new("viewer-smoke".into()),
        name: "合成手机".into(),
        selected: AtomicBool::new(true),
        visibility_epoch: AtomicU64::new(next_visibility_epoch()),
        minimized: AtomicBool::new(false),
        id: Mutex::new(id.into()),
        instance: next_window_instance(),
        opened: AtomicBool::new(false),
        coordinator: "synthetic".into(),
        source: "synthetic".into(),
        target: "synthetic".into(),
        permission: RemotePermission::View,
        cancelled: AtomicBool::new(false),
        retrying: AtomicBool::new(false),
        attempts: AtomicU32::new(0),
        frameless_recoveries: AtomicU32::new(0),
        recovery_allowed: AtomicBool::new(false),
        progress: Mutex::new(RecoveryProgress::default()),
    });
    app.state::<Windows>()
        .0
        .lock()
        .unwrap()
        .insert("viewer-smoke".into(), binding.clone());
    tauri::WebviewWindowBuilder::new(
        app,
        "viewer-smoke",
        tauri::WebviewUrl::App(format!("index.html?viewer={id}").into()),
    )
    .title("FarSail isolated viewer test")
    .inner_size(1000.0, 700.0)
    .maximized(true)
    .decorations(false)
    .build()?;
    binding.opened.store(true, Ordering::SeqCst);
    for number in 2..=3 {
        let id = format!("00000000-0000-0000-0000-{number:012}");
        let label = format!("viewer-cascade-{number}");
        let binding = Arc::new(Binding {
            host: Mutex::new(label.clone()),
            name: "合成手机".into(),
            selected: AtomicBool::new(true),
            visibility_epoch: AtomicU64::new(next_visibility_epoch()),
            minimized: AtomicBool::new(false),
            id: Mutex::new(id.clone()),
            instance: next_window_instance(),
            opened: AtomicBool::new(true),
            coordinator: "synthetic".into(),
            source: "synthetic".into(),
            target: "synthetic".into(),
            permission: RemotePermission::View,
            cancelled: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            attempts: AtomicU32::new(0),
            frameless_recoveries: AtomicU32::new(0),
            recovery_allowed: AtomicBool::new(false),
            progress: Mutex::new(RecoveryProgress::default()),
        });
        app.state::<Windows>()
            .0
            .lock()
            .unwrap()
            .insert(label.clone(), binding);
        tauri::WebviewWindowBuilder::new(
            app,
            &label,
            tauri::WebviewUrl::App(format!("index.html?viewer={id}").into()),
        )
        .title("FarSail cascade fixture")
        .inner_size(640.0, 620.0)
        .decorations(false)
        .build()?;
    }
    // A synthetic background tab exercises transfer into a real new WebView.
    // No account, capture permission or transport is created by this fixture.
    app.state::<Windows>().0.lock().unwrap().insert(
        "viewer-detach-fixture".into(),
        Arc::new(Binding {
            host: Mutex::new("viewer-smoke".into()),
            name: "可拆分合成标签".into(),
            selected: AtomicBool::new(false),
            visibility_epoch: AtomicU64::new(next_visibility_epoch()),
            minimized: AtomicBool::new(false),
            id: Mutex::new("00000000-0000-0000-0000-000000000004".into()),
            instance: next_window_instance(),
            opened: AtomicBool::new(true),
            coordinator: "synthetic".into(),
            source: "synthetic".into(),
            target: "synthetic".into(),
            permission: RemotePermission::View,
            cancelled: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            attempts: AtomicU32::new(0),
            frameless_recoveries: AtomicU32::new(0),
            recovery_allowed: AtomicBool::new(false),
            progress: Mutex::new(RecoveryProgress::default()),
        }),
    );
    Ok(())
}

#[cfg(debug_assertions)]
pub fn smoke_probe(webview: &tauri::Webview) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if webview.label() != "viewer-smoke" || STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = webview.eval(r#"setTimeout(async()=>{
      const invoke=window.__TAURI_INTERNALS__.invoke;
      const denied=[];
      try {
        for(let n=0;n<100 && !document.querySelector('.viewer-titlebar');n++) await new Promise(r=>setTimeout(r,100));
        const initial=await invoke('ipc_viewer_state');
        if(!initial.maximized) throw Error('viewer did not open maximized');
        if(initial.decorations || !document.querySelector('.viewer-titlebar')) throw Error('custom titlebar missing');
        for(const [cmd,args] of [['state',{}],['update_status',{}],['update_preferences',{preferences:{autoCheck:false,autoInstall:true}}],['update_check',{}],['update_download',{}],['update_install',{}],['call',{op:'admin_users',args:{}}],['set_server',{server:'http://127.0.0.1:1'}],['files_status',{}],['app_exit',{}],['files_enable',{enabled:true}],['remote_paste_files',{id:'other'}],['remote_send_files',{id:'other'}],['files_send',{id:'other'}],['files_accept',{id:'other',transferId:'other'}],['files_reject',{id:'other',transferId:'other'}],['files_cancel',{id:'other',transferId:'other'}],['share_enable',{}],['remote_watch',{enabled:true}],['remote_input',{id:'other',input:null}],['media_profile',{id:'other',profile:1}],['media_viewport',{id:'other',edge:704}],['transport_connect',{id:'other',permission:'view'}],['plugin:window|close',{label:'main'}]]) {
          let blocked=false; try { await invoke(cmd,args); } catch { blocked=true; }
          if(!blocked) throw Error('unexpected permission: '+cmd); denied.push(cmd);
        }
        await invoke('viewer_window_action',{action:'maximize'});
        await new Promise(r=>setTimeout(r,300));
        const restored=await invoke('ipc_viewer_state');
        if(restored.maximized) throw Error('restore failed');
        await invoke('viewer_window_action',{action:'maximize'});
        await new Promise(r=>setTimeout(r,300));
        const maximized=await invoke('ipc_viewer_state');
        if(!maximized.maximized) throw Error('maximize failed');
        const toggleFullscreen=()=>[...document.querySelectorAll('button')].find(b=>b.getAttribute('aria-label')==='全屏切换').click();
        toggleFullscreen();
        await new Promise(r=>setTimeout(r,300));
        const fullscreen=await invoke('ipc_viewer_state');
        if(!fullscreen.fullscreen) throw Error('fullscreen failed');
        if(document.querySelector('.viewer-titlebar')) throw Error('titlebar should hide in fullscreen');
        toggleFullscreen();
        await new Promise(r=>setTimeout(r,300));
        if(!document.querySelector('.viewer-titlebar')) throw Error('titlebar should return after fullscreen');
        await invoke('viewer_window_action',{action:'phone_layout'});
        await new Promise(r=>setTimeout(r,300));
        const phone=await invoke('ipc_viewer_state');
        if(phone.maximized || phone.width>641 || phone.height>901 || phone.height<=phone.width) throw Error('phone window sizing failed');
        await invoke('viewer_window_action',{action:'phone_layout',automatic:true});
        await invoke('viewer_window_action',{action:'phone_layout',landscape:true});
        await new Promise(r=>setTimeout(r,300));
        const game=await invoke('ipc_viewer_state');
        await invoke('viewer_window_action',{action:'phone_layout',landscape:false,automatic:true});
        const preserved=await invoke('ipc_viewer_state');
        if(Math.abs(preserved.width-game.width)>2 || Math.abs(preserved.height-game.height)>2) throw Error('automatic recovery layout overwrote manual window size');
        if(game.maximized || game.width<=game.height) throw Error('landscape game window sizing failed');
        await invoke('viewer_window_action',{action:'cascade'});
        await new Promise(r=>setTimeout(r,300));
        const cascade=await invoke('ipc_viewer_state');
        if(cascade.viewers.length!==3 || new Set(cascade.viewers.map(w=>`${w.x},${w.y}`)).size!==3) throw Error('independent viewers did not cascade');
        if(cascade.viewers.some(w=>w.maximized || w.fullscreen || w.minimized)) throw Error('cascade did not restore viewer windows');
        const moving=(await invoke('viewer_tabs')).find(t=>t.name==='可拆分合成标签');
        if(!moving) throw Error('missing synthetic detachable tab');
        await invoke('viewer_detach_tab',{instance:moving.instance});
        await new Promise(r=>setTimeout(r,500));
        const detached=await invoke('ipc_viewer_state');
        if(detached.viewers.length!==4 || (await invoke('viewer_tabs')).some(t=>t.instance===moving.instance)) throw Error('native tab transfer failed');
        let movedDenied=false;try{await invoke('remote_status',{id:moving.id})}catch(e){movedDenied=String(e).includes('无权操作')}
        if(!movedDenied) throw Error('old window retained moved-session permission');
        await invoke('viewer_window_action',{action:'connect'});
        const connectMain=await invoke('ipc_viewer_state');
        if(!connectMain.mainVisible || connectMain.mainMinimized) throw Error('connect did not restore main window');
        await invoke('viewer_window_action',{action:'minimize'});
        await new Promise(r=>setTimeout(r,300));
        const minimized=await invoke('ipc_viewer_state');
        if(!minimized.minimized || !minimized.mainExists) throw Error('minimize/main isolation failed');
        await invoke('ipc_smoke_report',{result:JSON.stringify({ok:true,denied,initial,restored,maximized,fullscreen,phone,game,preserved,cascade,detached,connectMain,minimized})});
        await invoke('viewer_window_action',{action:'close'});
      } catch(e) { await invoke('ipc_smoke_report',{result:JSON.stringify({ok:false,error:String(e),denied})}); }
    },800)"#);
}

#[cfg(debug_assertions)]
#[tauri::command]
pub fn ipc_viewer_state(window: tauri::WebviewWindow) -> Result<Value, String> {
    let size = window
        .inner_size()
        .map_err(|e| e.to_string())?
        .to_logical::<f64>(window.scale_factor().map_err(|e| e.to_string())?);
    let viewers: Vec<Value> = window.app_handle().webview_windows().values()
        .filter(|viewer| viewer.label().starts_with("viewer-"))
        .filter_map(|viewer| {
            let position = viewer.outer_position().ok()?;
            Some(json!({"x":position.x,"y":position.y,"maximized":viewer.is_maximized().ok()?,"fullscreen":viewer.is_fullscreen().ok()?,"minimized":viewer.is_minimized().ok()?}))
        }).collect();
    Ok(
        json!({"width":size.width,"height":size.height,"decorations":window.is_decorated().map_err(|e|e.to_string())?,"maximized":window.is_maximized().map_err(|e|e.to_string())?,"fullscreen":window.is_fullscreen().map_err(|e|e.to_string())?,"minimized":window.is_minimized().map_err(|e|e.to_string())?,"mainExists":window.app_handle().get_webview_window("main").is_some(),"mainVisible":window.app_handle().get_webview_window("main").and_then(|main|main.is_visible().ok()),"mainMinimized":window.app_handle().get_webview_window("main").and_then(|main|main.is_minimized().ok()),"viewers":viewers}),
    )
}
pub fn cancel(app: &tauri::AppHandle, label: &str) -> Vec<String> {
    let windows = app.state::<Windows>();
    let mut map = windows.0.lock().unwrap();
    let ids = cancel_host_tabs(&mut map, label);
    windows.1.lock().unwrap().remove(label);
    ids
}
fn cancel_host_tabs(map: &mut HashMap<String, Arc<Binding>>, label: &str) -> Vec<String> {
    let mut ids = Vec::new();
    map.retain(|_, b| {
        if b.host() != label {
            return true;
        }
        b.cancel_recovery();
        ids.push(b.id.lock().unwrap().clone());
        false
    });
    ids
}
pub fn cancel_all(app: &tauri::AppHandle) {
    let bindings = app.state::<Windows>();
    for b in bindings.0.lock().unwrap().values() {
        b.cancel_recovery();
    }
}
pub fn cancel_session(window: &tauri::WebviewWindow, id: &str) -> Result<(), String> {
    let bindings = window.state::<Windows>();
    let map = bindings.0.lock().unwrap();
    cancel_current_session(&map, window.label(), id)
}

fn cancel_current_session(
    map: &HashMap<String, Arc<Binding>>,
    caller: &str,
    id: &str,
) -> Result<(), String> {
    for binding in map.values() {
        if caller != "main" && binding.host() != caller {
            continue;
        }
        // Keep the current ID locked through cancellation. The map key is
        // the original window name and can still contain an old session ID.
        let current = binding.id.lock().unwrap();
        if current.as_str() == id {
            if caller != "main"
                && (binding.cancelled.load(Ordering::SeqCst)
                    || binding.retrying.load(Ordering::SeqCst))
            {
                return Err("当前会话已结束或正在恢复".into());
            }
            binding.cancel_recovery();
            return Ok(());
        }
    }
    // The main window also stops incoming transports without viewer tabs.
    if caller == "main" {
        Ok(())
    } else {
        Err("此窗口无权操作该会话".into())
    }
}
#[tauri::command]
pub fn viewer_recovery_status(
    window: tauri::WebviewWindow,
    instance: Option<String>,
) -> Result<Value, String> {
    let binding = window_binding(&window, instance.as_deref())?;
    Ok(binding.recovery_status(Instant::now()))
}
#[tauri::command]
pub async fn viewer_reconnect(
    window: tauri::WebviewWindow,
    manual: Option<bool>,
    instance: Option<String>,
) -> Result<Value, String> {
    let app = window.app_handle();
    let binding = window_binding(&window, instance.as_deref())?;
    if binding.cancelled.load(Ordering::SeqCst) || binding.retrying.swap(true, Ordering::SeqCst) {
        return Err("重连已取消或正在进行".into());
    }
    let remote = app.state::<Arc<RemoteRuntime>>().inner().clone();
    let client = app.state::<Arc<NativeClient>>().inner().clone();
    let old = binding.id.lock().unwrap().clone();
    let mut exhausted = false;
    let result = async {
        let status = remote.status(&old).await;
        // When a prior retry outlives the local status cache, the coordinator
        // still has to verify the original session before issuing another request.
        let verify_prior_grant = status.as_ref().map_or(true, Binding::recheck_prior_grant);
        if manual.unwrap_or(false) {
            binding.begin_manual_recovery(status.as_ref())?;
        } else {
            let status = status?;
            binding.begin_automatic_recovery(&status)?;
        }
        remote.trace_recovery(&old, 0, "start", if manual.unwrap_or(false) { "manual" } else { "automatic" });
        for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
            let Some(delay) = binding.next_attempt(Instant::now()) else { break; };
            tokio::time::sleep(delay).await;
            if binding.cancelled.load(Ordering::SeqCst) { return Err("重连已取消".into()); }
            let state = client.public_state().await;
            if !binding.same_client(&state) { return Err("登录、设备或协调服务已改变，请从设备列表重新连接".into()); }
            let verified_owner = if verify_prior_grant {
                let row = match client.call("remote_status", json!({"id":old})).await {
                    Ok(row) => row,
                    Err(e) if recovery_read_can_retry(&e) => {
                        remote.trace_recovery(&old, attempt, "prior_status", "temporarily_unavailable");
                        continue;
                    }
                    Err(_) => {
                        remote.trace_recovery(&old, attempt, "prior_status", "unavailable");
                        return Err("无法核对原会话授权，已停止重新申请".into());
                    }
                };
                let user = match client.call("me", Value::Null).await {
                    Ok(user) => user,
                    Err(e) if recovery_read_can_retry(&e) => continue,
                    Err(_) => return Err("无法核对原登录账号，已停止重新申请".into()),
                };
                if !binding.permits_fresh_request(&old, &row, &user) {
                    remote.trace_recovery(&old, attempt, "prior_status", match row["state"].as_str() {
                        Some("revoked") => "revoked", Some("denied") => "denied", _ => "unverified"
                    });
                    return Err("原会话已撤销或设备身份已改变，已停止重新申请".into());
                }
                if binding.cancelled.load(Ordering::SeqCst) { return Err("重连已取消".into()); }
                Some(user)
            } else { None };
            binding.set_phase(RecoveryPhase::Requesting);
            remote.trace_recovery(&old, attempt, "request", "sending");
            // Fresh coordinator decision; no grant or approval from the old session is reused.
            let request = match client.call("request", json!({"source_device_id":binding.source,"target_device_id":binding.target,"permission":binding.permission})).await {
                Ok(r) => r,
                Err(farsail_client::Error::Network(_)) => continue,
                Err(_) => return Err("目标设备已停止共享、授权不可用或身份已失效；请手动重新连接".into()),
            };
            let id = request["id"].as_str().ok_or("invalid request")?.to_owned();
            remote.trace_recovery(&id, attempt, "request", "awaiting_approval");
            *binding.id.lock().unwrap() = id.clone();
            binding.set_phase(RecoveryPhase::AwaitingApproval);
            let mut connected = false;
            for _ in 0..20 {
                if binding.cancelled.load(Ordering::SeqCst) { break; }
                tokio::time::sleep(Duration::from_secs(1)).await;
                match client.call("remote_status", json!({"id":id})).await {
                    Ok(r) if r["state"] == "approved" => {
                        if binding.cancelled.load(Ordering::SeqCst) { break; }
                        if let Some(owner) = &verified_owner {
                            let state = client.public_state().await;
                            if !binding.same_client(&state) || !binding.matches_request(&id, &r, owner) {
                                remote.trace_recovery(&id, attempt, "approval", "identity_changed");
                                binding.cancel_recovery();
                                break;
                            }
                            // The decision and issuance of its grant are separate coordinator writes.
                            if r.get("grant_expires_at").is_some_and(Value::is_null) { continue; }
                            if !binding.permits_fresh_request(&id, &r, owner) {
                                binding.cancel_recovery();
                                break;
                            }
                        }
                        binding.set_phase(RecoveryPhase::Connecting);
                        remote.trace_recovery(&id, attempt, "approval", "approved");
                        connected = tokio::select! {
                            biased;
                            _ = binding.wait_cancelled() => false,
                            result = client.connect_transport(&id, binding.permission) => match result {
                                Ok(_) => true,
                                Err(error) => {
                                    if recovery_authorization_ended(&error) {
                                        remote.trace_recovery(&id, attempt, "transport", "authorization_ended");
                                        binding.cancel_recovery();
                                    } else {
                                        remote.trace_recovery(&id, attempt, "transport", "unavailable");
                                    }
                                    false
                                }
                            },
                        };
                        break;
                    }
                    Ok(r) if r["state"] != "pending" => {
                        remote.trace_recovery(&id, attempt, "approval", match r["state"].as_str() {
                            Some("denied") => "denied", Some("revoked") => "revoked", Some("expired") => "expired", _ => "unverified"
                        });
                        // Explicit refusal/revocation/expiry ends this recovery cycle.
                        binding.cancel_recovery();
                        break;
                    }
                    Err(error) if recovery_authorization_ended(&error) => {
                        binding.cancel_recovery();
                        break;
                    }
                    _ => (),
                }
            }
            if connected && !binding.cancelled.load(Ordering::SeqCst) {
                remote.trace_recovery(&id, attempt, "transport", "connected");
                return Ok(json!({"id":id}));
            }
            remote.stop(&id).await;
            let _ = client.call("revoke_remote", json!({"id":id})).await;
            if binding.cancelled.load(Ordering::SeqCst) { return Err("重连已取消或授权已结束".into()); }
            if verify_prior_grant {
                *binding.id.lock().unwrap() = old.clone();
            }
        }
        exhausted = binding.attempts.load(Ordering::SeqCst) == MAX_RECOVERY_ATTEMPTS;
        Err("自动重连未成功，请检查网络并重新发起连接".into())
    }.await;
    binding.finish_recovery(result.is_ok(), exhausted);
    if result.is_err() {
        remote.trace_recovery(&old, binding.attempts.load(Ordering::SeqCst), "end",
            if binding.cancelled.load(Ordering::SeqCst) { "cancelled" } else if exhausted { "attempts_exhausted" } else { "stopped" });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cascade_keeps_titlebars_distinct_and_inside_scaled_work_areas() {
        for (origin, area, size) in [
            ((-1280.0, 40.0), (1280.0, 984.0), (640.0, 820.0)),
            ((0.0, 0.0), (1920.0, 1040.0), (1000.0, 720.0)),
        ] {
            let first = cascade_position(origin, area, size, 0);
            let second = cascade_position(origin, area, size, 1);
            assert_eq!((second.0 - first.0, second.1 - first.1), (36.0, 36.0));
            for index in 0..100 {
                let (x, y) = cascade_position(origin, area, size, index);
                assert!(x >= origin.0 && y >= origin.1);
                assert!(x + size.0 <= origin.0 + area.0);
                assert!(y + size.1 <= origin.1 + area.1);
            }
        }
    }
    fn binding() -> Binding {
        Binding {
            host: Mutex::new("viewer-a".into()),
            name: "测试设备".into(),
            selected: AtomicBool::new(true),
            visibility_epoch: AtomicU64::new(next_visibility_epoch()),
            minimized: AtomicBool::new(false),
            id: Mutex::new("synthetic".into()),
            instance: next_window_instance(),
            opened: AtomicBool::new(true),
            coordinator: "original".into(),
            source: "source".into(),
            target: "target".into(),
            permission: RemotePermission::Control,
            cancelled: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            attempts: AtomicU32::new(0),
            frameless_recoveries: AtomicU32::new(0),
            recovery_allowed: AtomicBool::new(false),
            progress: Mutex::new(RecoveryProgress::default()),
        }
    }

    #[test]
    fn automatic_video_recovery_is_bounded_when_new_sessions_do_not_stream() {
        let binding = binding();
        let status = json!({"reason":"stalled_peer_stream","retryable":true,"accepted_frames":0});
        for _ in 0..MAX_RECOVERY_ATTEMPTS {
            assert!(binding.begin_automatic_recovery(&status).is_ok());
            binding.finish_recovery(true, false);
        }
        assert!(binding.begin_automatic_recovery(&status).is_err());
        let streamed = json!({"reason":"stalled_peer_stream","retryable":true,"accepted_frames":100});
        assert!(binding.begin_automatic_recovery(&streamed).is_ok());
        binding.finish_recovery(true, false);
        assert!(binding.begin_automatic_recovery(&status).is_ok());
    }
    #[test]
    fn transport_close_isolates_five_phone_tabs_and_rejects_stale_session_ids() {
        let tabs: Vec<_> = (1..=5)
            .map(|n| {
                let tab = Arc::new(binding());
                *tab.id.lock().unwrap() = format!("phone-{n}");
                tab
            })
            .collect();
        let mut map: HashMap<_, _> = tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| (format!("viewer-phone-{}", index + 1), tab.clone()))
            .collect();

        assert!(cancel_current_session(&map, "viewer-foreign", "phone-2").is_err());
        tabs[4].retrying.store(true, Ordering::SeqCst);
        assert!(cancel_current_session(&map, "viewer-a", "phone-5").is_err());
        *tabs[4].id.lock().unwrap() = "phone-5-new".into();
        tabs[4].retrying.store(false, Ordering::SeqCst);
        assert!(cancel_current_session(&map, "viewer-a", "phone-5").is_err());
        cancel_current_session(&map, "main", "phone-5").unwrap();
        assert!(tabs.iter().all(|tab| !tab.cancelled.load(Ordering::SeqCst)));

        cancel_current_session(&map, "viewer-a", "phone-2").unwrap();
        for (index, tab) in tabs.iter().enumerate() {
            assert_eq!(tab.cancelled.load(Ordering::SeqCst), index == 1);
        }
        assert!(scoped_binding(&map, "viewer-a", "phone-5-new").is_ok());

        let other = Arc::new(binding());
        *other.host.lock().unwrap() = "viewer-b".into();
        map.insert("viewer-b".into(), other.clone());
        let mut closed = cancel_host_tabs(&mut map, "viewer-a");
        closed.sort();
        assert_eq!(closed, ["phone-1", "phone-2", "phone-3", "phone-4", "phone-5-new"]);
        assert!(tabs.iter().all(|tab| tab.cancelled.load(Ordering::SeqCst)));
        assert_eq!(map.len(), 1);
        assert!(!other.cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn concurrent_windows_keep_session_scope_and_recovery_independent() {
        let a = Arc::new(binding());
        let mut other = binding();
        other.host = Mutex::new("viewer-b".into());
        let b = Arc::new(other);
        *a.id.lock().unwrap() = "phone-a".into();
        *b.id.lock().unwrap() = "phone-b".into();
        let map = HashMap::from([
            ("viewer-a".into(), a.clone()),
            ("viewer-b".into(), b.clone()),
        ]);
        assert_ne!(a.instance, b.instance);
        assert!(scoped_binding(&map, "viewer-a", "phone-a").is_ok());
        assert!(scoped_binding(&map, "viewer-b", "phone-b").is_ok());
        assert!(scoped_binding(&map, "viewer-a", "phone-b").is_err());
        assert!(scoped_binding(&map, "viewer-b", "phone-a").is_err());
        a.begin_recovery(false, true).unwrap();
        *a.id.lock().unwrap() = "phone-a-new".into();
        assert!(scoped_binding(&map, "viewer-a", "phone-a").is_err());
        assert!(scoped_binding(&map, "viewer-a", "phone-a-new").is_ok());
        a.cancel_recovery();
        assert!(scoped_binding(&map, "viewer-a", "phone-a-new").is_err());
        assert!(scoped_binding(&map, "viewer-b", "phone-b").is_ok());
        assert!(b.window_active(true));
        assert_eq!(b.recovery_status(Instant::now())["phase"], "idle");
    }
    #[test]
    fn moving_a_live_tab_preserves_lease_identity_and_changes_only_window_scope() {
        let first = tab("1", "viewer-group", false);
        let moving = tab("2", "viewer-group", true);
        let other = tab("3", "viewer-other", true);
        *first.id.lock().unwrap() = "first-session".into();
        *moving.id.lock().unwrap() = "moving-session".into();
        *other.id.lock().unwrap() = "other-session".into();
        let mut map = HashMap::from([
            ("first".into(), first.clone()),
            ("moving".into(), moving.clone()),
            ("other".into(), other.clone()),
        ]);
        let before = moving.visibility_epoch.load(Ordering::SeqCst);
        assert!(!move_tab(&mut map, &moving, "viewer-detached").unwrap());
        assert!(Arc::ptr_eq(&map["moving"], &moving));
        assert_eq!(*moving.id.lock().unwrap(), "moving-session");
        assert!(moving.visibility_epoch.load(Ordering::SeqCst) > before);
        assert!(
            first.selected.load(Ordering::SeqCst)
                && moving.selected.load(Ordering::SeqCst)
                && other.selected.load(Ordering::SeqCst)
        );
        assert!(scoped_binding(&map, "viewer-group", "moving-session").is_err());
        assert!(scoped_binding(&map, "viewer-detached", "moving-session").is_ok());
        assert!(scoped_binding(&map, "viewer-detached", "first-session").is_err());
        assert!(!moving.cancelled.load(Ordering::SeqCst));
        assert_eq!(moving.recovery_status(Instant::now())["phase"], "idle");
    }
    #[test]
    fn tabs_share_only_their_own_window_and_close_independently() {
        let a = Arc::new(binding());
        let b = Arc::new(binding());
        *a.id.lock().unwrap() = "phone-a".into();
        *b.id.lock().unwrap() = "phone-b".into();
        let map = HashMap::from([
            ("viewer-a".into(), a.clone()),
            ("viewer-b".into(), b.clone()),
        ]);
        assert!(scoped_binding(&map, "viewer-a", "phone-b").is_ok());
        assert!(scoped_binding(&map, "viewer-other", "phone-b").is_err());
        a.cancel_recovery();
        assert!(scoped_binding(&map, "viewer-a", "phone-a").is_err());
        assert!(scoped_binding(&map, "viewer-a", "phone-b").is_ok());
        b.begin_recovery(false, true).unwrap();
        *b.id.lock().unwrap() = "phone-b-new".into();
        assert!(scoped_binding(&map, "viewer-a", "phone-b").is_err());
        assert!(scoped_binding(&map, "viewer-a", "phone-b-new").is_ok());
    }
    fn tab(instance: &str, host: &str, selected: bool) -> Arc<Binding> {
        let mut tab = binding();
        tab.instance = instance.into();
        tab.host = Mutex::new(host.into());
        tab.select(selected);
        Arc::new(tab)
    }
    #[test]
    fn closing_selected_tab_prefers_right_neighbor_then_left_in_numeric_order() {
        for (closing, expected) in [("2", "10"), ("10", "30"), ("30", "10")] {
            let tabs =
                ["30", "2", "10"].map(|instance| tab(instance, "viewer-a", instance == closing));
            let other = tab("20", "viewer-other", true);
            let mut map: HashMap<_, _> = tabs
                .iter()
                .map(|tab| (format!("viewer-{}", tab.instance), tab.clone()))
                .collect();
            map.insert("viewer-other".into(), other.clone());
            let closing = tabs.iter().find(|tab| tab.instance == closing).unwrap();
            closing.cancel_recovery();
            assert!(!detach_tab(&mut map, closing));
            assert!(closing.cancelled.load(Ordering::SeqCst));
            assert!(!map.values().any(|tab| Arc::ptr_eq(tab, closing)));
            assert_eq!(map.len(), 3);
            let selected: Vec<_> = map
                .values()
                .filter(|tab| tab.host() == "viewer-a" && tab.selected.load(Ordering::SeqCst))
                .map(|tab| tab.instance.as_str())
                .collect();
            assert_eq!(selected, [expected]);
            assert!(other.selected.load(Ordering::SeqCst));
            assert!(!other.cancelled.load(Ordering::SeqCst));
            assert!(map.values().any(|tab| Arc::ptr_eq(tab, &other)));
        }
    }
    #[test]
    fn closing_background_tab_keeps_current_selection_and_other_windows() {
        let current = tab("30", "viewer-a", true);
        let closing = tab("10", "viewer-a", false);
        let other = tab("20", "viewer-other", true);
        let mut map = HashMap::from([
            ("viewer-current".into(), current.clone()),
            ("viewer-closing".into(), closing.clone()),
            ("viewer-other".into(), other.clone()),
        ]);
        closing.cancel_recovery();
        assert!(!detach_tab(&mut map, &closing));
        assert!(current.selected.load(Ordering::SeqCst));
        assert!(!current.cancelled.load(Ordering::SeqCst));
        assert!(other.selected.load(Ordering::SeqCst));
        assert_eq!(map.len(), 2);
    }
    #[test]
    fn closing_last_tab_reports_only_its_host_empty_and_repeated_close_cannot_select() {
        let closing = tab("10", "viewer-a", true);
        let other = tab("20", "viewer-other", false);
        let mut map = HashMap::from([
            ("viewer-closing".into(), closing.clone()),
            ("viewer-other".into(), other.clone()),
        ]);
        closing.cancel_recovery();
        assert!(detach_tab(&mut map, &closing));
        assert!(detach_tab(&mut map, &closing));
        assert!(!other.selected.load(Ordering::SeqCst));
        assert!(!other.cancelled.load(Ordering::SeqCst));
        assert_eq!(map.len(), 1);
    }
    #[test]
    fn window_instance_survives_fresh_session_recovery() {
        let binding = binding();
        let instance = binding.instance.clone();
        binding.begin_recovery(false, true).unwrap();
        binding.next_attempt(Instant::now()).unwrap();
        *binding.id.lock().unwrap() = "fresh-request".into();
        binding.finish_recovery(true, false);
        assert_eq!(binding.instance, instance);
        assert!(binding.window_active(true));
    }
    #[test]
    fn only_a_built_present_uncancelled_window_is_active() {
        let binding = binding();
        assert!(binding.window_active(true));
        assert!(!binding.window_active(false));
        binding.opened.store(false, Ordering::SeqCst);
        assert!(!binding.window_active(true));
        binding.opened.store(true, Ordering::SeqCst);
        binding.cancel_recovery();
        assert!(!binding.window_active(true));
    }
    #[test]
    fn replacement_window_never_reuses_the_old_instance() {
        let old = binding();
        old.cancel_recovery();
        let replacement = binding();
        assert_eq!(*old.id.lock().unwrap(), *replacement.id.lock().unwrap());
        assert_ne!(old.instance, replacement.instance);
        assert!(!old.window_active(true));
        assert!(replacement.window_active(true));
    }
    #[test]
    fn exhausted_recovery_can_restart_but_refusal_or_stop_cannot() {
        let binding = binding();
        assert!(binding.begin_recovery(true, false).is_err());
        assert!(binding.begin_recovery(false, false).is_err());
        binding.begin_recovery(false, true).unwrap();
        binding.attempts.store(3, Ordering::SeqCst);
        binding.begin_recovery(true, false).unwrap();
        assert_eq!(binding.attempts.load(Ordering::SeqCst), 0);
        binding.cancelled.store(true, Ordering::SeqCst);
        assert!(binding.begin_recovery(true, false).is_err());
        assert!(binding.begin_recovery(false, true).is_err());
    }
    #[test]
    fn only_current_closed_manual_retry_reasons_arm_a_fresh_cycle() {
        for reason in [
            "authorization_failed",
            "revoked",
            "lease_expired",
            "input_failed",
            "stopped",
            "network_timeout",
        ] {
            let binding = binding();
            binding.arm_manual_retry(
                &json!({"id":"synthetic","state":"closed","reason":reason}),
            );
            assert!(binding.begin_recovery(true, false).is_err(), "{reason}");
        }
        for status in [
            json!({"id":"other","state":"closed","reason":"capture_failed"}),
            json!({"id":"other","state":"closed","reason":"session_ended"}),
            json!({"id":"other","state":"closed","reason":"lease_expired"}),
            json!({"id":"synthetic","state":"direct","reason":"lease_expired"}),
            json!({"id":"synthetic","state":"direct","reason":"capture_failed"}),
            json!({"id":"synthetic","state":"direct","reason":"session_ended"}),
            json!({"state":"closed","reason":"capture_failed"}),
        ] {
            let binding = binding();
            binding.arm_manual_retry(&status);
            assert!(binding.begin_recovery(true, false).is_err());
        }
        let binding = binding();
        binding.arm_manual_retry(
            &json!({"id":"synthetic","state":"closed","reason":"capture_failed"}),
        );
        assert!(
            binding.begin_recovery(false, false).is_err(),
            "capture failure remains ineligible for automatic reconnect"
        );
        binding.begin_recovery(true, false).unwrap();
        assert_eq!(binding.recovery_status(Instant::now())["cycle"], 1);
        binding.finish_recovery(false, false);
        assert!(
            binding.begin_recovery(true, false).is_err(),
            "an early refusal cannot silently reuse eligibility"
        );
    }
    #[test]
    fn renewal_failure_rechecks_original_grant_and_keeps_manual_retry() {
        let automatic = binding();
        let mut ended = json!({"id":"synthetic","state":"closed","reason":"renewal_failed","retryable":false});
        assert!(Binding::recheck_prior_grant(&ended));
        assert!(automatic.begin_automatic_recovery(&ended).is_err());
        ended["retryable"] = json!(true);
        automatic.begin_automatic_recovery(&ended).unwrap();
        let owner = json!({"id":"owner"});
        let mut prior = json!({"id":"synthetic","requester_id":"owner","source_device_id":"source",
            "target_device_id":"target","permission":"control","grant_expires_at":"deadline","state":"approved"});
        assert!(automatic.permits_fresh_request("synthetic", &prior, &owner));
        for value in ["revoked", "rejected"] {
            prior["state"] = json!(value);
            assert!(!automatic.permits_fresh_request("synthetic", &prior, &owner));
        }
        prior["state"] = json!("approved");
        assert!(!automatic.permits_fresh_request("synthetic", &prior, &json!({"id":"different"})));
        prior["target_device_id"] = json!("different");
        assert!(!automatic.permits_fresh_request("synthetic", &prior, &owner));
        automatic.finish_recovery(false, false);
        assert!(automatic.begin_automatic_recovery(&ended).is_err());

        let manual = binding();
        manual.begin_manual_recovery(Ok(&ended)).unwrap();
        manual.cancel_recovery();
        assert!(manual.begin_manual_recovery(Ok(&ended)).is_err());
    }
    #[test]
    fn generic_end_requires_an_explicit_request_and_a_rechecked_original_grant() {
        let binding = binding();
        let ended = json!({"id":"synthetic","state":"closed","reason":"session_ended","retryable":true});
        assert!(binding.begin_automatic_recovery(&ended).is_err());
        assert!(binding.begin_recovery(true, false).is_err());
        assert!(Binding::recheck_prior_grant(&ended));
        binding.begin_manual_recovery(Ok(&ended)).unwrap();
        let user = json!({"id":"owner"});
        let mut prior = json!({"id":"synthetic","requester_id":"owner","source_device_id":"source",
            "target_device_id":"target","permission":"control","grant_expires_at":"recorded","state":"approved"});
        assert!(binding.permits_fresh_request("synthetic", &prior, &user));
        prior["state"] = json!("revoked");
        assert!(!binding.permits_fresh_request("synthetic", &prior, &user));
        binding.cancel_recovery();
        assert!(binding.begin_manual_recovery(Ok(&ended)).is_err());
    }
    #[test]
    fn known_terminal_reasons_override_a_previous_retry_cycle() {
        for reason in ["stopped", "revoked", "authorization_failed", "input_failed", "input_sequence", "invalid_media_ack"] {
            let binding = binding();
            binding.begin_recovery(false, true).unwrap();
            binding.finish_recovery(false, true);
            let terminal = json!({"id":"synthetic","state":"closed","reason":reason,"retryable":true});
            assert!(binding.begin_automatic_recovery(&terminal).is_err(), "{reason}");
            assert!(binding.begin_manual_recovery(Ok(&terminal)).is_err(), "{reason}");
        }
    }
    #[test]
    fn expired_transport_checks_prior_grant_identity_and_honors_revocation_and_refusal() {
        let binding = binding();
        let user = json!({"id":"owner"});
        let row = json!({"id":"old", "requester_id":"owner", "source_device_id":"source",
            "target_device_id":"target", "permission":"control", "grant_expires_at":"prior deadline",
            "state":"expired"});
        assert!(binding.permits_fresh_request("old", &row, &user));
        let queue = json!({"reason":"input_queue_timeout","retryable":true});
        assert!(Binding::recheck_prior_grant(&queue));
        binding.begin_automatic_recovery(&queue).unwrap();
        for (field, value) in [
            ("state",json!("revoked")), ("state",json!("rejected")), ("state",json!("pending")),
            ("requester_id",json!("another user")), ("source_device_id",json!("another computer")),
            ("target_device_id",json!("another phone")), ("permission",json!("view")),
            ("grant_expires_at",Value::Null), ("id",json!("another session")),
        ] {
            let mut other = row.clone();
            other[field] = value;
            assert!(!binding.permits_fresh_request("old", &other, &user), "{field}");
        }
        let ended = json!({"reason":"lease_expired","retryable":true});
        binding.begin_automatic_recovery(&ended).unwrap();
        binding.finish_recovery(false, false);
        assert!(binding.begin_automatic_recovery(&ended).is_err());
        assert!(binding.begin_recovery(true, false).is_err());
        assert!(recovery_authorization_ended(&farsail_client::Error::Http(403, String::new())));
        assert!(recovery_authorization_ended(&farsail_client::Error::Invalid(
            farsail_transport::Error::Denied.to_string()
        )));
        assert!(!recovery_authorization_ended(&farsail_client::Error::Http(503, String::new())));
    }
    #[test]
    fn recovery_waits_for_the_new_grant_before_connecting() {
        let binding = binding();
        let user = json!({"id":"owner"});
        let mut row = json!({"id":"new", "requester_id":"owner", "source_device_id":"source",
            "target_device_id":"target", "permission":"control", "state":"approved",
            "grant_expires_at":null});
        assert!(binding.matches_request("new", &row, &user));
        assert!(!binding.permits_fresh_request("new", &row, &user));
        row["grant_expires_at"] = json!("issued");
        assert!(binding.permits_fresh_request("new", &row, &user));
        row["target_device_id"] = json!("other");
        assert!(!binding.matches_request("new", &row, &user));
        for code in [408, 429, 500, 503] {
            assert!(recovery_read_can_retry(&farsail_client::Error::Http(code, String::new())));
        }
        for code in [401, 403, 404, 410] {
            assert!(!recovery_read_can_retry(&farsail_client::Error::Http(code, String::new())));
        }
    }
    #[test]
    fn stalled_stream_requires_same_coordinator_and_prior_approval_then_a_new_grant() {
        let binding = binding();
        let client = json!({"server":"original", "deviceId":"source", "signedIn":true});
        assert!(binding.same_client(&client));
        for (key, value) in [("server",json!("other")), ("deviceId",json!("different")), ("signedIn",json!(false))] {
            let mut other = client.clone();
            other[key] = value;
            assert!(!binding.same_client(&other));
        }
        let ended = json!({"reason":"stalled_peer_stream","retryable":true});
        assert!(Binding::recheck_prior_grant(&ended));
        assert!(!Binding::recheck_prior_grant(&json!({"reason":"stopped"})));
        let owner = json!({"id":"same-owner"});
        let mut row = json!({"id":"old","requester_id":"same-owner","source_device_id":"source",
            "target_device_id":"target","permission":"control","grant_expires_at":"recorded","state":"approved"});
        assert!(binding.permits_fresh_request("old", &row, &owner));
        assert!(!binding.permits_fresh_request("new", &row, &owner));
        row["id"] = json!("new");
        assert!(binding.permits_fresh_request("new", &row, &owner));
        row["state"] = json!("rejected");
        assert!(!binding.permits_fresh_request("new", &row, &owner));
        binding.begin_automatic_recovery(&ended).unwrap();
        binding.finish_recovery(false, false);
        assert!(binding.begin_automatic_recovery(&ended).is_err());
    }
    #[test]
    fn stopping_overrides_capture_manual_retry_before_or_after_arming() {
        let capture = json!({"id":"synthetic","state":"closed","reason":"capture_failed"});
        for cancel_first in [false, true] {
            let binding = binding();
            if cancel_first {
                binding.cancel_recovery();
            }
            binding.arm_manual_retry(&capture);
            binding.cancel_recovery();
            assert!(binding.begin_recovery(true, false).is_err());
            assert_eq!(
                binding.recovery_status(Instant::now())["manualRetryAllowed"],
                false
            );
        }
    }
    #[test]
    fn progress_follows_attempt_stages_and_the_real_backoff_deadline() {
        let binding = binding();
        let now = Instant::now();
        assert_eq!(binding.recovery_status(now)["phase"], "idle");
        binding.retrying.store(true, Ordering::SeqCst);
        binding.begin_recovery(false, true).unwrap();
        assert_eq!(binding.next_attempt(now), Some(Duration::from_secs(2)));
        let backoff = binding.recovery_status(now + Duration::from_millis(500));
        assert_eq!(backoff["cycle"], 1);
        assert_eq!(backoff["attempt"], 1);
        assert_eq!(backoff["maxAttempts"], 3);
        assert_eq!(backoff["phase"], "backoff");
        assert_eq!(backoff["retryInMs"], 1500);
        assert_eq!(backoff["manualRetryAllowed"], false);
        assert_eq!(
            binding.recovery_status(now + Duration::from_secs(3))["retryInMs"],
            0
        );
        for (phase, expected) in [
            (RecoveryPhase::Requesting, "requesting"),
            (RecoveryPhase::AwaitingApproval, "awaiting_approval"),
            (RecoveryPhase::Connecting, "connecting"),
        ] {
            binding.set_phase(phase);
            let status = binding.recovery_status(now);
            assert_eq!(status["phase"], expected);
            assert_eq!(status["attempt"], 1);
            assert_eq!(status["cycle"], 1);
            assert!(status["retryInMs"].is_null());
        }
        binding.finish_recovery(true, false);
        assert_eq!(binding.recovery_status(now)["phase"], "connected");
        assert_eq!(binding.recovery_status(now)["manualRetryAllowed"], false);
        assert!(binding.begin_recovery(true, false).is_err());
    }
    #[test]
    fn only_exhausted_recoverable_attempts_offer_a_fresh_manual_cycle() {
        let binding = binding();
        let now = Instant::now();
        binding.retrying.store(true, Ordering::SeqCst);
        binding.begin_recovery(false, true).unwrap();
        for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
            assert_eq!(
                binding.next_attempt(now),
                Some(Duration::from_secs(u64::from(attempt) * 2))
            );
        }
        assert!(binding.next_attempt(now).is_none());
        assert_eq!(binding.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(binding.recovery_status(now)["manualRetryAllowed"], false);
        binding.finish_recovery(false, true);
        assert_eq!(binding.recovery_status(now)["phase"], "failed");
        assert_eq!(binding.recovery_status(now)["manualRetryAllowed"], true);
        binding.retrying.store(true, Ordering::SeqCst);
        binding.begin_recovery(true, false).unwrap();
        assert_eq!(binding.recovery_status(now)["cycle"], 2);
        assert_eq!(binding.recovery_status(now)["attempt"], 0);
        assert_eq!(binding.recovery_status(now)["manualRetryAllowed"], false);
        assert_eq!(binding.next_attempt(now), Some(Duration::from_secs(2)));
    }
    #[test]
    fn early_identity_or_authorisation_failure_cannot_offer_manual_recovery() {
        let binding = binding();
        let now = Instant::now();
        binding.retrying.store(true, Ordering::SeqCst);
        binding.begin_recovery(false, true).unwrap();
        binding.next_attempt(now).unwrap();
        binding.set_phase(RecoveryPhase::Requesting);
        binding.finish_recovery(false, false);
        let status = binding.recovery_status(now);
        assert_eq!(status["phase"], "failed");
        assert_eq!(status["attempt"], 1);
        assert_eq!(status["manualRetryAllowed"], false);
        assert!(binding.begin_recovery(true, false).is_err());
        // A later independently eligible network failure still starts its own cycle.
        binding.begin_recovery(false, true).unwrap();
        assert_eq!(binding.recovery_status(now)["cycle"], 2);
    }
    #[test]
    fn cancellation_overrides_late_phase_and_connection_results() {
        let binding = binding();
        let now = Instant::now();
        binding.retrying.store(true, Ordering::SeqCst);
        binding.begin_recovery(false, true).unwrap();
        binding.next_attempt(now).unwrap();
        binding.cancel_recovery();
        binding.set_phase(RecoveryPhase::AwaitingApproval);
        binding.set_phase(RecoveryPhase::Connecting);
        binding.finish_recovery(true, true);
        let status = binding.recovery_status(now);
        assert_eq!(status["phase"], "cancelled");
        assert_eq!(status["manualRetryAllowed"], false);
        assert!(status["retryInMs"].is_null());
        assert!(binding.next_attempt(now).is_none());
        assert!(binding.begin_recovery(true, false).is_err());
        assert!(binding.begin_recovery(false, true).is_err());
    }
    #[test]
    fn progress_is_preserved_while_a_fresh_request_replaces_the_session_id() {
        let binding = binding();
        let now = Instant::now();
        binding.begin_recovery(false, true).unwrap();
        binding.next_attempt(now).unwrap();
        binding.set_phase(RecoveryPhase::AwaitingApproval);
        let before = binding.recovery_status(now);
        *binding.id.lock().unwrap() = "fresh-request".into();
        assert_eq!(binding.recovery_status(now), before);
    }
}
