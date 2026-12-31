use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::SinkExt;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use serde_json::{Value, json};
use tokio::io::{self, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, RwLock, broadcast};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::engine::batch::{self, BatchExecutor, BatchExpect, BatchStep};
use crate::engine::desktop::{
    self, CaptureRequest, CoordinateMapper, DesktopBackend, DesktopError, MonitorInfo,
    MouseButton, NormPoint, Observation, Primitive, Rect, UiaElementInfo,
};
use crate::engine::journal::SessionJournal;
use crate::engine::workflow::{Workflow, WorkflowStore, now_epoch_ms, sanitize_id};

#[cfg(target_os = "windows")]
use crate::engine::desktop::win32::{
    uia_cache::{self, InvokeAction, UiaShadowCache},
    vision_ocr, win32_msg,
};

#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, LoadCursorFromFileW, OCR_NORMAL,
    SPI_SETCURSORS, SetSystemCursor, SystemParametersInfoW,
};

const DEFAULT_WS_ADDR: &str = "127.0.0.1:8787";
const DEFAULT_BRIDGE_PORT: u16 = 8789;
const DEFAULT_CURSOR_UDP_ADDR: &str = "127.0.0.1:8788";
const DEFAULT_STALENESS_TTL: Duration = Duration::from_secs(65);
const NOTIFY_IO_TIMEOUT: Duration = Duration::from_millis(100);
const MIN_SESSION_SECS: u64 = 10;
const DEFAULT_NOTCH_COOLDOWN: Duration = Duration::from_secs(MIN_SESSION_SECS);
const DEFAULT_CURSOR_RESTORE: Duration = Duration::from_secs(MIN_SESSION_SECS);
const MAX_AGENT_NAME_CHARS: usize = 40;

#[derive(Clone, Debug)]
pub struct McpTargets {
    pub bridge_addr: Option<String>,
    pub agent_config_path: Option<PathBuf>,
    pub cursor_udp_addr: Option<String>,
    pub enable_os_cursor: bool,
    pub cooldown_duration: Duration,
    pub cursor_restore_duration: Duration,
}

impl McpTargets {
    pub fn from_env() -> Self {
        let port = std::env::var("GITDIVE_BRIDGE_PORT")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_BRIDGE_PORT);
        let agent_config_path = std::env::var_os("APPDATA")
            .map(|dir| PathBuf::from(dir).join("com.app.agent").join("agent.json"));
        Self {
            bridge_addr: Some(format!("127.0.0.1:{port}")),
            agent_config_path,
            cursor_udp_addr: Some(DEFAULT_CURSOR_UDP_ADDR.to_string()),
            enable_os_cursor: true,
            cooldown_duration: DEFAULT_NOTCH_COOLDOWN,
            cursor_restore_duration: DEFAULT_CURSOR_RESTORE,
        }
    }
}

pub fn sanitize_agent_name(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = trimmed.chars().take(MAX_AGENT_NAME_CHARS).collect();
    let capped = capped.trim().to_string();
    (!capped.is_empty()).then_some(capped)
}

pub fn infer_provider(agent_name: &str, explicit: Option<&str>) -> &'static str {
    if let Some(p) = explicit.map(|s| s.trim().to_ascii_lowercase()) {
        match p.as_str() {
            "claude" => return "claude",
            "openai" => return "openai",
            "gemini" => return "gemini",
            _ => {}
        }
    }
    let lower = agent_name.to_ascii_lowercase();
    if lower.contains("claude") || lower.contains("anthropic") {
        "claude"
    } else if lower.contains("openai")
        || lower.contains("chatgpt")
        || lower.contains("codex")
        || lower.contains("gpt")
    {
        "openai"
    } else {
        "gemini"
    }
}

pub fn resolve_agent_identity(
    args_name: Option<&str>,
    session_name: Option<&str>,
    env_name: Option<&str>,
) -> String {
    args_name
        .and_then(sanitize_agent_name)
        .or_else(|| session_name.and_then(sanitize_agent_name))
        .or_else(|| env_name.and_then(sanitize_agent_name))
        .unwrap_or_else(|| "MCP Agent".to_string())
}

pub fn build_agent_state(
    status: &str,
    agent_name: &str,
    provider: Option<&str>,
    version: &str,
    thinking_level: &str,
    moving: bool,
) -> Value {
    let clean_name = sanitize_agent_name(agent_name).unwrap_or_else(|| "GitDive".to_string());
    let resolved_provider = infer_provider(&clean_name, provider);
    json!({
        "status": status,
        "provider": resolved_provider,
        "agentName": clean_name,
        "version": version,
        "thinkingLevel": thinking_level,
        "isAssistant": true,
        "moving": moving,
    })
}

pub fn standby_agent_state() -> Value {
    build_agent_state("ready", "GitDive", Some("gitdive"), "GitDive", "", false)
}

pub fn idle_agent_state() -> Value {
    json!({
        "status": "idle",
        "provider": "gemini",
        "agentName": "",
        "version": "",
        "thinkingLevel": "",
        "isAssistant": false,
        "moving": false,
        "mouseLocked": false,
        "lockWarningAt": 0,
    })
}

fn action_label(action: &str) -> &'static str {
    match action {
        "move" => "Moving mouse",
        "click" => "Clicking",
        "drag" => "Dragging",
        "scroll" => "Scrolling",
        "text" => "Typing",
        "key" => "Pressing keys",
        _ => "Acting",
    }
}

fn resolve_cursor_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("public").join("cursor").join("Blueness.cur"));
            candidates.push(dir.join("resources").join("public").join("cursor").join("Blueness.cur"));
            candidates.push(dir.join("..\\..\\public\\cursor\\Blueness.cur"));
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../public/cursor/Blueness.cur"));
    candidates.push(PathBuf::from("d:\\Developing\\Workspace\\GitDive\\public\\cursor\\Blueness.cur"));
    candidates.into_iter().find(|p| p.exists())
}

#[cfg(target_os = "windows")]
fn set_agent_cursor() -> bool {
    let Some(cursor_path) = resolve_cursor_path() else {
        return false;
    };
    let mut path: Vec<u16> = cursor_path.to_string_lossy().encode_utf16().collect();
    path.push(0);
    unsafe {
        let hcur = LoadCursorFromFileW(path.as_ptr());
        if hcur.is_null() {
            return false;
        }
        SetSystemCursor(hcur, OCR_NORMAL) != 0
    }
}

#[cfg(not(target_os = "windows"))]
fn set_agent_cursor() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn set_os_mouse_lock(locked: bool) {
    crate::engine::desktop::win32::set_physical_mouse_lock(locked);
}

#[cfg(not(target_os = "windows"))]
fn set_os_mouse_lock(_locked: bool) {}

#[cfg(target_os = "windows")]
fn restore_system_cursor() {
    unsafe {
        SystemParametersInfoW(SPI_SETCURSORS, 0, std::ptr::null_mut(), 0);
    }
}

#[cfg(not(target_os = "windows"))]
fn restore_system_cursor() {}

#[cfg(target_os = "windows")]
fn physical_mouse_blocked_seq() -> u64 {
    crate::engine::desktop::win32::physical_mouse_blocked_seq()
}

#[cfg(not(target_os = "windows"))]
fn physical_mouse_blocked_seq() -> u64 {
    0
}

#[cfg(target_os = "windows")]
fn double_esc_unlock_seq() -> u64 {
    crate::engine::desktop::win32::double_esc_unlock_seq()
}

#[cfg(not(target_os = "windows"))]
fn double_esc_unlock_seq() -> u64 {
    0
}

async fn send_cursor_udp(addr: Option<&str>, msg: &str) {
    let Some(addr) = addr else {
        return;
    };
    if let Ok(sock) = UdpSocket::bind("127.0.0.1:0").await {
        let _ = sock.send_to(msg.as_bytes(), addr).await;
    }
}

async fn push_bridge_state(addr: Option<&str>, state: &Value) {
    let Some(addr) = addr else {
        return;
    };
    let mut line = state.to_string();
    line.push('\n');
    let addr = addr.to_string();
    let _ = tokio::time::timeout(NOTIFY_IO_TIMEOUT, async move {
        if let Ok(mut stream) = TcpStream::connect(&addr).await {
            let _ = stream.write_all(line.as_bytes()).await;
            let _ = stream.flush().await;
        }
    })
    .await;
}

async fn push_agent_activity(
    config_path: Option<&Path>,
    state: &str,
    agent_name: &str,
    detail: Option<&str>,
) {
    let Some(path) = config_path else {
        return;
    };
    let Ok(raw) = tokio::fs::read_to_string(path).await else {
        return;
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(port) = cfg.get("port").and_then(|v| v.as_u64()).and_then(|p| u16::try_from(p).ok())
    else {
        return;
    };
    let Some(token) = cfg.get("token").and_then(|v| v.as_str()) else {
        return;
    };
    let body = json!({
        "state": state,
        "name": agent_name,
        "project": "Workspace",
        "detail": detail,
    })
    .to_string();
    let req = format!(
        "POST /activity HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let _ = tokio::time::timeout(NOTIFY_IO_TIMEOUT, async move {
        if let Ok(mut stream) = TcpStream::connect(addr).await {
            let _ = stream.write_all(req.as_bytes()).await;
            let _ = stream.flush().await;
            let mut drain = [0u8; 256];
            let _ = stream.read(&mut drain).await;
        }
    })
    .await;
}

async fn emit_notch_state(
    targets: &McpTargets,
    bridge_state: &Value,
    agent_state: &str,
    agent_name: &str,
    detail: Option<&str>,
) {
    tokio::join!(
        push_bridge_state(targets.bridge_addr.as_deref(), bridge_state),
        push_agent_activity(
            targets.agent_config_path.as_deref(),
            agent_state,
            agent_name,
            detail,
        ),
    );
}

pub async fn start_ws_bridge(tx: broadcast::Sender<String>) {
    let port = std::env::var("GITDIVE_BRIDGE_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_BRIDGE_PORT);
    let ingest_addr = format!("127.0.0.1:{port}");
    start_ws_bridge_on(DEFAULT_WS_ADDR, &ingest_addr, tx, DEFAULT_STALENESS_TTL).await;
}

pub async fn start_ws_bridge_on(
    ws_addr: &str,
    ingest_addr: &str,
    tx: broadcast::Sender<String>,
    staleness_ttl: Duration,
) {
    let ws_listener = match TcpListener::bind(ws_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("GitDive WS bridge bind failed on {ws_addr}: {err}");
            return;
        }
    };
    let ingest_listener = match TcpListener::bind(ingest_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("GitDive TCP ingest bind failed on {ingest_addr}: {err}");
            return;
        }
    };
    start_ws_bridge_listeners(ws_listener, ingest_listener, tx, staleness_ttl).await;
}

pub async fn start_ws_bridge_listeners(
    ws_listener: TcpListener,
    ingest_listener: TcpListener,
    tx: broadcast::Sender<String>,
    staleness_ttl: Duration,
) {
    let latest_state: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
    let last_active_at: Arc<Mutex<Option<tokio::time::Instant>>> = Arc::new(Mutex::new(None));

    // TCP JSON-line ingest task
    {
        let tx = tx.clone();
        let latest_state = Arc::clone(&latest_state);
        let last_active_at = Arc::clone(&last_active_at);
        tokio::spawn(async move {
            while let Ok((stream, _)) = ingest_listener.accept().await {
                let tx = tx.clone();
                let latest_state = Arc::clone(&latest_state);
                let last_active_at = Arc::clone(&last_active_at);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let status = val.get("status").and_then(|s| s.as_str()).unwrap_or("");
                        {
                            let mut guard = last_active_at.lock().await;
                            if status == "active" || status == "thinking" {
                                *guard = Some(tokio::time::Instant::now());
                            } else if status == "ready" || status == "idle" {
                                *guard = None;
                            }
                        }
                        let owned = trimmed.to_string();
                        *latest_state.write().await = Some(owned.clone());
                        let _ = tx.send(owned);
                    }
                });
            }
        });
    }

    // Staleness TTL watchdog task: prevents crashed/SIGKILLed MCP processes from leaving Notch stuck active
    {
        let tx = tx.clone();
        let latest_state = Arc::clone(&latest_state);
        let last_active_at = Arc::clone(&last_active_at);
        let tick_interval = (staleness_ttl / 2).clamp(Duration::from_millis(20), Duration::from_millis(500));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tick_interval).await;
                let expired = {
                    let mut guard = last_active_at.lock().await;
                    match *guard {
                        Some(ts) if ts.elapsed() >= staleness_ttl => {
                            *guard = None;
                            true
                        }
                        _ => false,
                    }
                };
                if expired {
                    let standby = standby_agent_state().to_string();
                    *latest_state.write().await = Some(standby.clone());
                    let _ = tx.send(standby);
                }
            }
        });
    }

    while let Ok((stream, _)) = ws_listener.accept().await {
        let mut rx = tx.subscribe();
        let latest_state = Arc::clone(&latest_state);
        tokio::spawn(async move {
            let Ok(mut ws) = accept_async(stream).await else {
                return;
            };
            if let Some(snapshot) = latest_state.read().await.clone() {
                if ws.send(Message::Text(snapshot.into())).await.is_err() {
                    return;
                }
            }
            loop {
                match rx.recv().await {
                    Ok(msg) => {
                        if ws.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

#[derive(Clone, Debug)]
struct SessionGeometry {
    last_obs_id: u64,
    virtual_bounds: Rect,
    last_obs_bounds: Rect,
    monitors: Vec<MonitorInfo>,
    monitors_norm: Vec<(String, f64, f64, f64, f64)>,
    cur_x: f64,
    cur_y: f64,
}

impl SessionGeometry {
    fn new() -> Self {
        let default_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        Self {
            last_obs_id: 0,
            virtual_bounds: default_bounds,
            last_obs_bounds: default_bounds,
            monitors: Vec::new(),
            monitors_norm: Vec::new(),
            cur_x: 0.5,
            cur_y: 0.5,
        }
    }
}

fn phys_to_norm_unclamped(bounds: Rect, px: i32, py: i32) -> (f64, f64) {
    let w = f64::from(bounds.width.saturating_sub(1).max(1));
    let h = f64::from(bounds.height.saturating_sub(1).max(1));
    let nx = (f64::from(px) - f64::from(bounds.x)) / w;
    let ny = (f64::from(py) - f64::from(bounds.y)) / h;
    (nx, ny)
}

fn norm_to_physical_rect(bounds: Rect, nx: f64, ny: f64) -> (i32, i32) {
    let w = f64::from(bounds.width.saturating_sub(1));
    let h = f64::from(bounds.height.saturating_sub(1));
    let px = (f64::from(bounds.x) + nx * w).round() as i32;
    let py = (f64::from(bounds.y) + ny * h).round() as i32;
    (px, py)
}

fn apply_observation_state(
    obs: &Observation,
    backend: &dyn DesktopBackend,
    state: &mut SessionGeometry,
) {
    state.last_obs_id = obs.observation_id;
    state.last_obs_bounds = obs.bounds;
    state.monitors = obs.monitors.clone();
    state.virtual_bounds = CoordinateMapper::new(obs.monitors.clone())
        .ok()
        .and_then(|m| m.bounds(None).ok())
        .unwrap_or(obs.bounds);

    let vx = f64::from(state.virtual_bounds.x);
    let vy = f64::from(state.virtual_bounds.y);
    let vw = f64::from(state.virtual_bounds.width.max(1));
    let vh = f64::from(state.virtual_bounds.height.max(1));

    state.monitors_norm = obs
        .monitors
        .iter()
        .map(|m| {
            (
                m.id.clone(),
                (f64::from(m.bounds.x) - vx) / vw,
                (f64::from(m.bounds.y) - vy) / vh,
                f64::from(m.bounds.width) / vw,
                f64::from(m.bounds.height) / vh,
            )
        })
        .collect();

    let pointer_phys = obs
        .pointer
        .as_ref()
        .and_then(|p| p.point.to_pixel(obs.bounds).ok())
        .or_else(|| backend.sensor_snapshot().map(|s| s.phys));
    if let Some((px, py)) = pointer_phys {
        let (nx, ny) = NormPoint::from_pixel(state.virtual_bounds, px, py)
            .map(|p| (p.x, p.y))
            .unwrap_or_else(|_| phys_to_norm_unclamped(state.virtual_bounds, px, py));
        state.cur_x = nx;
        state.cur_y = ny;
    }
}

fn resolve_pixel(
    monitors: &[MonitorInfo],
    virtual_bounds: Rect,
    mon_id: Option<&str>,
    x_opt: Option<f64>,
    y_opt: Option<f64>,
    fallback_px: (i32, i32),
) -> Result<(i32, i32), DesktopError> {
    let target_bounds = if let Some(id) = mon_id {
        monitors
            .iter()
            .find(|m| m.id == id || m.id.eq_ignore_ascii_case(id))
            .map(|m| m.bounds)
            .ok_or_else(|| DesktopError::InvalidInput(format!("monitor {id}")))?
    } else {
        virtual_bounds
    };
    let px = match x_opt {
        Some(x) => NormPoint { x, y: 0.0 }.to_pixel(target_bounds)?.0,
        None => fallback_px.0,
    };
    let py = match y_opt {
        Some(y) => NormPoint { x: 0.0, y }.to_pixel(target_bounds)?.1,
        None => fallback_px.1,
    };
    Ok((px, py))
}

async fn ensure_obs_covers(
    backend: &dyn DesktopBackend,
    state: &mut SessionGeometry,
    points: &[(i32, i32)],
) -> Result<(), DesktopError> {
    let needs_refresh = state.last_obs_id == 0
        || points
            .iter()
            .any(|&(px, py)| !state.last_obs_bounds.contains(px, py));
    if needs_refresh {
        let obs = backend.observe(CaptureRequest::default()).await?;
        apply_observation_state(&obs, backend, state);
    }
    Ok(())
}

fn resolve_point(
    monitors_norm: &[(String, f64, f64, f64, f64)],
    mon_id: Option<&str>,
    x_opt: Option<f64>,
    y_opt: Option<f64>,
    fallback_x: f64,
    fallback_y: f64,
) -> (f64, f64) {
    if let Some(id) = mon_id {
        if let Some((_, mx, my, mw, mh)) = monitors_norm.iter().find(|(mid, ..)| mid == id) {
            // Only transform coordinates explicitly supplied in monitor-local space;
            // fallback coordinates (`cur_x`/`cur_y`) are already virtual-desktop normalized.
            let rx = match x_opt {
                Some(x) => mx + x * mw,
                None => fallback_x,
            };
            let ry = match y_opt {
                Some(y) => my + y * mh,
                None => fallback_y,
            };
            return (rx, ry);
        }
    }
    (x_opt.unwrap_or(fallback_x), y_opt.unwrap_or(fallback_y))
}

fn target_norm_for_action(
    action: &str,
    args: &Value,
    monitors_norm: &[(String, f64, f64, f64, f64)],
    cur_x: f64,
    cur_y: f64,
) -> Option<(f64, f64)> {
    let mon_id = args["monitor"].as_str();
    match action {
        "move" | "click" => Some(resolve_point(
            monitors_norm,
            mon_id,
            Some(args["x"].as_f64().unwrap_or(0.5)),
            Some(args["y"].as_f64().unwrap_or(0.5)),
            0.5,
            0.5,
        )),
        "drag" => {
            let (fx, fy) = resolve_point(
                monitors_norm,
                mon_id,
                args["x"].as_f64(),
                args["y"].as_f64(),
                cur_x,
                cur_y,
            );
            Some(resolve_point(
                monitors_norm,
                mon_id,
                args["to_x"].as_f64(),
                args["to_y"].as_f64(),
                fx,
                fy,
            ))
        }
        "scroll" => Some(resolve_point(
            monitors_norm,
            mon_id,
            args["x"].as_f64(),
            args["y"].as_f64(),
            cur_x,
            cur_y,
        )),
        _ => None,
    }
}

async fn run_desktop_action(
    backend: &dyn DesktopBackend,
    state: &mut SessionGeometry,
    resolved_target_px: Option<(i32, i32)>,
    action: &str,
    args: &Value,
) -> Result<((i32, i32), (f64, f64)), DesktopError> {
    let mon_id = args["monitor"].as_str();
    let cancel = CancellationToken::new();
    let cur_px = norm_to_physical_rect(state.virtual_bounds, state.cur_x, state.cur_y);
    match action {
        "drag" => {
            let from_px = if let Some(px) = resolved_target_px {
                px
            } else {
                resolve_pixel(
                    &state.monitors,
                    state.virtual_bounds,
                    mon_id,
                    args["x"].as_f64(),
                    args["y"].as_f64(),
                    cur_px,
                )?
            };
            let to_px = resolve_pixel(
                &state.monitors,
                state.virtual_bounds,
                mon_id,
                args["to_x"].as_f64(),
                args["to_y"].as_f64(),
                from_px,
            )?;
            ensure_obs_covers(backend, state, &[from_px, to_px]).await?;
            let from = NormPoint::from_pixel(state.last_obs_bounds, from_px.0, from_px.1)?;
            let to = NormPoint::from_pixel(state.last_obs_bounds, to_px.0, to_px.1)?;
            backend
                .apply(
                    state.last_obs_id,
                    Primitive::Drag {
                        from,
                        to,
                        button: MouseButton::Left,
                    },
                    cancel,
                )
                .await
                .map(|_| {
                    (
                        to_px,
                        phys_to_norm_unclamped(state.virtual_bounds, to_px.0, to_px.1),
                    )
                })
        }
        "scroll" => {
            let target_px = if let Some(px) = resolved_target_px {
                px
            } else {
                resolve_pixel(
                    &state.monitors,
                    state.virtual_bounds,
                    mon_id,
                    args["x"].as_f64(),
                    args["y"].as_f64(),
                    cur_px,
                )?
            };
            ensure_obs_covers(backend, state, &[target_px]).await?;
            let target = NormPoint::from_pixel(state.last_obs_bounds, target_px.0, target_px.1)?;
            let delta = args["delta"].as_i64().unwrap_or(-120) as i32;
            backend
                .apply(
                    state.last_obs_id,
                    Primitive::Scroll { target, delta },
                    cancel,
                )
                .await
                .map(|_| {
                    (
                        target_px,
                        phys_to_norm_unclamped(state.virtual_bounds, target_px.0, target_px.1),
                    )
                })
        }
        "text" => {
            let text = args["text"].as_str().unwrap_or("").to_string();
            backend
                .apply(state.last_obs_id, Primitive::Text(text), cancel)
                .await
                .map(|_| (cur_px, (state.cur_x, state.cur_y)))
        }
        "key" => {
            let chord: Vec<String> = args["chord"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            backend
                .apply(state.last_obs_id, Primitive::Key { chord }, cancel)
                .await
                .map(|_| (cur_px, (state.cur_x, state.cur_y)))
        }
        _ => Err(DesktopError::InvalidInput("Unknown action".into())),
    }
}

struct ClosedLoopOutcome {
    status: &'static str,
    final_norm: (f64, f64),
    report: Value,
}

fn parse_mouse_button(raw: Option<&str>) -> MouseButton {
    match raw.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("right") => MouseButton::Right,
        Some("middle") => MouseButton::Middle,
        _ => MouseButton::Left,
    }
}

fn element_matches_expect(el: Option<&UiaElementInfo>, expect: &Value) -> bool {
    let Some(el) = el else {
        return false;
    };
    if let Some(exp_name) = expect["name"].as_str() {
        if !exp_name.is_empty()
            && !el.name.to_lowercase().contains(&exp_name.to_lowercase())
        {
            return false;
        }
    }
    if let Some(exp_type) = expect["control_type"].as_str() {
        if !exp_type.is_empty()
            && el.control_type.to_lowercase() != exp_type.to_lowercase()
        {
            return false;
        }
    }
    true
}

fn format_fg(w: &Option<desktop::WindowInfo>) -> Value {
    match w {
        Some(win) => json!({
            "id": win.id,
            "title": win.title,
            "app": win.app,
        }),
        None => Value::Null,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_closed_loop_action(
    backend: &dyn DesktopBackend,
    targets: &McpTargets,
    agent_name: &str,
    explicit_provider: Option<&str>,
    state: &mut SessionGeometry,
    action: &str,
    args: &Value,
) -> Result<ClosedLoopOutcome, DesktopError> {
    let started = tokio::time::Instant::now();
    let elapsed_ms = || started.elapsed().as_millis() as u64;
    let mut events: Vec<Value> = Vec::new();
    let cancel = CancellationToken::new();

    let snap_before = backend.sensor_snapshot();
    let fg_before = snap_before.as_ref().and_then(|s| s.foreground.clone());
    let start_px = snap_before
        .as_ref()
        .map(|s| s.phys)
        .unwrap_or_else(|| norm_to_physical_rect(state.virtual_bounds, state.cur_x, state.cur_y));
    let (start_x, start_y) = phys_to_norm_unclamped(state.virtual_bounds, start_px.0, start_px.1);

    let mon_id = args["monitor"].as_str();
    let verify_mode = args["verify"].as_str().unwrap_or("pointer");
    let expect_obj = args.get("expect").filter(|v| v.is_object());

    // Optional semantic UIA targeting: `target: { uia_name, control_type, automation_id, scope, monitor }`.
    let mut resolved_from_target: Option<(i32, i32, Option<String>)> = None;
    if let Some(target_obj) = args.get("target").filter(|v| v.is_object()) {
        let phase_state = build_agent_state(
            "active",
            agent_name,
            explicit_provider,
            "Locating",
            "MCP",
            true,
        );
        emit_notch_state(targets, &phase_state, "tool", agent_name, Some("Locating")).await;
        let t_name = target_obj["uia_name"]
            .as_str()
            .or_else(|| target_obj["name"].as_str());
        let t_type = target_obj["control_type"].as_str();
        let t_aid = target_obj["automation_id"].as_str();
        let t_monitor = target_obj["monitor"].as_str().or(mon_id);
        let default_scope = if t_monitor.is_some() { "all" } else { "active" };
        let t_scope = target_obj["scope"].as_str().unwrap_or(default_scope);
        let found = backend.uia_locate_in_monitor(t_name, t_type, t_aid, t_scope, t_monitor, 1);
        if let Some(el) = found.into_iter().next() {
            events.push(json!({
                "t": elapsed_ms(),
                "kind": "located",
                "name": el.name,
                "control_type": el.control_type,
                "center": el.center,
            }));
            let mon = el.monitor.or_else(|| t_monitor.map(String::from));
            resolved_from_target = Some((el.center[0], el.center[1], mon));
        } else {
            events.push(json!({ "t": elapsed_ms(), "kind": "locate_miss" }));
            let err_state = build_agent_state(
                "error",
                agent_name,
                explicit_provider,
                "Target Not Found",
                "MCP",
                false,
            );
            emit_notch_state(
                targets,
                &err_state,
                "tool",
                agent_name,
                Some("Target Not Found"),
            )
            .await;
            let report = json!({
                "status": "mismatch",
                "reason": "target_not_found",
                "requested": { "target": target_obj },
                "actual": Value::Null,
                "under_pointer": Value::Null,
                "cursor_shape": snap_before.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                "foreground": { "before": format_fg(&fg_before), "after": format_fg(&fg_before) },
                "ui_changed": false,
                "events": events,
                "duration_ms": elapsed_ms(),
            });
            return Ok(ClosedLoopOutcome {
                status: "mismatch",
                final_norm: (start_x, start_y),
                report,
            });
        }
    }

    if matches!(action, "move" | "click") {
        let (target_px, req_mon) = if let Some((px, py, m)) = resolved_from_target {
            ((px, py), m)
        } else {
            let px = resolve_pixel(
                &state.monitors,
                state.virtual_bounds,
                mon_id,
                Some(args["x"].as_f64().unwrap_or(0.5)),
                Some(args["y"].as_f64().unwrap_or(0.5)),
                start_px,
            )?;
            (px, mon_id.map(String::from))
        };

        if state.last_obs_bounds != state.virtual_bounds {
            ensure_obs_covers(backend, state, &[start_px, target_px]).await?;
        } else {
            ensure_obs_covers(backend, state, &[target_px]).await?;
        }

        let target_obs_pt =
            NormPoint::from_pixel(state.last_obs_bounds, target_px.0, target_px.1)?;
        let (tx, ty) = phys_to_norm_unclamped(state.virtual_bounds, target_px.0, target_px.1);
        let pre_hash = backend.capture_region_hash(target_px, 48);

        let dist_px =
            ((target_px.0 - start_px.0) as f64).hypot((target_px.1 - start_px.1) as f64);
        let steps = (dist_px / 28.0).round().clamp(6.0, 40.0) as usize;

        let move_state = build_agent_state(
            "active",
            agent_name,
            explicit_provider,
            "Moving",
            "MCP",
            true,
        );
        emit_notch_state(targets, &move_state, "tool", agent_name, Some("Moving")).await;
        events.push(json!({
            "t": elapsed_ms(),
            "kind": "move_start",
            "from": [start_px.0, start_px.1],
            "to": [target_px.0, target_px.1],
            "steps": steps,
        }));

        for i in 1..=steps {
            if backend.physical_input_since(started) {
                events.push(json!({ "t": elapsed_ms(), "kind": "aborted_human" }));
                let snap = backend.sensor_snapshot();
                let actual_px = snap.as_ref().map(|s| s.phys).unwrap_or(start_px);
                let err_px = ((actual_px.0 - target_px.0) as f64)
                    .hypot((actual_px.1 - target_px.1) as f64);
                let err_state = build_agent_state(
                    "error",
                    agent_name,
                    explicit_provider,
                    "Human Override",
                    "MCP",
                    false,
                );
                emit_notch_state(
                    targets,
                    &err_state,
                    "tool",
                    agent_name,
                    Some("Human Override"),
                )
                .await;
                let report = json!({
                    "status": "aborted_human",
                    "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1] },
                    "actual": {
                        "phys": [actual_px.0, actual_px.1],
                        "error_px": (err_px * 10.0).round() / 10.0,
                        "monitor": snap.as_ref().map(|s| s.monitor.clone()),
                    },
                    "under_pointer": Value::Null,
                    "cursor_shape": snap.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                    "foreground": {
                        "before": format_fg(&fg_before),
                        "after": format_fg(&snap.as_ref().and_then(|s| s.foreground.clone())),
                    },
                    "ui_changed": false,
                    "events": events,
                    "duration_ms": elapsed_ms(),
                });
                return Ok(ClosedLoopOutcome {
                    status: "aborted_human",
                    final_norm: phys_to_norm_unclamped(
                        state.virtual_bounds,
                        actual_px.0,
                        actual_px.1,
                    ),
                    report,
                });
            }

            let t = i as f64 / steps as f64;
            let ease = if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
            };
            let ix = (start_px.0 as f64 + (target_px.0 - start_px.0) as f64 * ease).round() as i32;
            let iy = (start_px.1 as f64 + (target_px.1 - start_px.1) as f64 * ease).round() as i32;
            if i < steps
                && !state.monitors.is_empty()
                && !state.monitors.iter().any(|m| m.bounds.contains(ix, iy))
            {
                continue;
            }
            let Ok(step_obs_pt) = NormPoint::from_pixel(state.last_obs_bounds, ix, iy) else {
                continue;
            };
            backend
                .apply(
                    state.last_obs_id,
                    Primitive::Move { point: step_obs_pt },
                    cancel.clone(),
                )
                .await?;

            // Mid-flight drift measurement & correction.
            if verify_mode != "none" {
                if let Some(snap) = backend.sensor_snapshot() {
                    let step_err =
                        ((snap.phys.0 - ix) as f64).hypot((snap.phys.1 - iy) as f64);
                    if step_err > 3.0 {
                        events.push(json!({
                            "t": elapsed_ms(),
                            "kind": "drift_correct",
                            "step": i,
                            "error_px": (step_err * 10.0).round() / 10.0,
                        }));
                        backend
                            .apply(
                                state.last_obs_id,
                                Primitive::Move { point: step_obs_pt },
                                cancel.clone(),
                            )
                            .await?;
                    }
                }
            }

            if targets.enable_os_cursor {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        // Final position verification with up to 3 corrective retries.
        let verify_state = build_agent_state(
            "active",
            agent_name,
            explicit_provider,
            "Verifying",
            "MCP",
            true,
        );
        emit_notch_state(targets, &verify_state, "tool", agent_name, Some("Verifying")).await;

        let mut actual_px = target_px;
        let mut error_px = 0.0_f64;
        if verify_mode != "none" {
            for attempt in 0..=3 {
                if backend.physical_input_since(started) {
                    events.push(json!({ "t": elapsed_ms(), "kind": "aborted_human" }));
                    let snap = backend.sensor_snapshot();
                    let cur_px = snap.as_ref().map(|s| s.phys).unwrap_or(actual_px);
                    let err_state = build_agent_state(
                        "error",
                        agent_name,
                        explicit_provider,
                        "Human Override",
                        "MCP",
                        false,
                    );
                    emit_notch_state(
                        targets,
                        &err_state,
                        "tool",
                        agent_name,
                        Some("Human Override"),
                    )
                    .await;
                    let report = json!({
                        "status": "aborted_human",
                        "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1] },
                        "actual": {
                            "phys": [cur_px.0, cur_px.1],
                            "error_px": (((cur_px.0 - target_px.0) as f64).hypot((cur_px.1 - target_px.1) as f64) * 10.0).round() / 10.0,
                            "monitor": snap.as_ref().map(|s| s.monitor.clone()),
                        },
                        "under_pointer": Value::Null,
                        "cursor_shape": snap.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                        "foreground": {
                            "before": format_fg(&fg_before),
                            "after": format_fg(&snap.as_ref().and_then(|s| s.foreground.clone())),
                        },
                        "ui_changed": false,
                        "events": events,
                        "duration_ms": elapsed_ms(),
                    });
                    return Ok(ClosedLoopOutcome {
                        status: "aborted_human",
                        final_norm: phys_to_norm_unclamped(
                            state.virtual_bounds,
                            cur_px.0,
                            cur_px.1,
                        ),
                        report,
                    });
                }
                if let Some(snap) = backend.sensor_snapshot() {
                    actual_px = snap.phys;
                    error_px = ((actual_px.0 - target_px.0) as f64)
                        .hypot((actual_px.1 - target_px.1) as f64);
                    if error_px <= 2.0 {
                        break;
                    }
                    if attempt < 3 {
                        events.push(json!({
                            "t": elapsed_ms(),
                            "kind": "verify_retry",
                            "attempt": attempt + 1,
                            "error_px": (error_px * 10.0).round() / 10.0,
                        }));
                        backend
                            .apply(
                                state.last_obs_id,
                                Primitive::Move {
                                    point: target_obs_pt,
                                },
                                cancel.clone(),
                            )
                            .await?;
                    }
                } else {
                    break;
                }
            }

            if error_px > 2.0 {
                let snap = backend.sensor_snapshot();
                events.push(json!({
                    "t": elapsed_ms(),
                    "kind": "verify_failed",
                    "error_px": (error_px * 10.0).round() / 10.0,
                }));
                let err_state = build_agent_state(
                    "error",
                    agent_name,
                    explicit_provider,
                    "Move Failed",
                    "MCP",
                    false,
                );
                emit_notch_state(
                    targets,
                    &err_state,
                    "tool",
                    agent_name,
                    Some("Move Failed"),
                )
                .await;
                let report = json!({
                    "status": "failed",
                    "reason": "pointer_verification_failed",
                    "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1] },
                    "actual": {
                        "phys": [actual_px.0, actual_px.1],
                        "error_px": (error_px * 10.0).round() / 10.0,
                        "monitor": snap.as_ref().map(|s| s.monitor.clone()),
                    },
                    "under_pointer": backend.uia_element_at(actual_px.0, actual_px.1),
                    "cursor_shape": snap.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                    "foreground": {
                        "before": format_fg(&fg_before),
                        "after": format_fg(&snap.as_ref().and_then(|s| s.foreground.clone())),
                    },
                    "ui_changed": false,
                    "events": events,
                    "duration_ms": elapsed_ms(),
                });
                return Ok(ClosedLoopOutcome {
                    status: "failed",
                    final_norm: phys_to_norm_unclamped(
                        state.virtual_bounds,
                        actual_px.0,
                        actual_px.1,
                    ),
                    report,
                });
            }
        }

        // Dwell briefly before reading hover state & element under pointer.
        if targets.enable_os_cursor {
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let under_pointer = backend.uia_element_at(actual_px.0, actual_px.1);
        let snap_hover = backend.sensor_snapshot();

        // Check `expect` before clicking.
        if let Some(exp) = expect_obj {
            if !element_matches_expect(under_pointer.as_ref(), exp) {
                events.push(json!({ "t": elapsed_ms(), "kind": "expect_mismatch" }));
                let err_state = build_agent_state(
                    "error",
                    agent_name,
                    explicit_provider,
                    "Mismatch",
                    "MCP",
                    false,
                );
                emit_notch_state(targets, &err_state, "tool", agent_name, Some("Mismatch")).await;
                let report = json!({
                    "status": "mismatch",
                    "reason": "expect_element_mismatch",
                    "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1], "expect": exp },
                    "actual": {
                        "phys": [actual_px.0, actual_px.1],
                        "error_px": (error_px * 10.0).round() / 10.0,
                        "monitor": snap_hover.as_ref().map(|s| s.monitor.clone()),
                    },
                    "under_pointer": under_pointer,
                    "cursor_shape": snap_hover.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                    "foreground": {
                        "before": format_fg(&fg_before),
                        "after": format_fg(&snap_hover.as_ref().and_then(|s| s.foreground.clone())),
                    },
                    "ui_changed": false,
                    "events": events,
                    "duration_ms": elapsed_ms(),
                });
                return Ok(ClosedLoopOutcome {
                    status: "mismatch",
                    final_norm: (tx, ty),
                    report,
                });
            }
        }

        if action == "click" {
            if backend.physical_input_since(started) {
                events.push(json!({ "t": elapsed_ms(), "kind": "aborted_human" }));
                let err_state = build_agent_state(
                    "error",
                    agent_name,
                    explicit_provider,
                    "Human Override",
                    "MCP",
                    false,
                );
                emit_notch_state(
                    targets,
                    &err_state,
                    "tool",
                    agent_name,
                    Some("Human Override"),
                )
                .await;
                let report = json!({
                    "status": "aborted_human",
                    "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1] },
                    "actual": {
                        "phys": [actual_px.0, actual_px.1],
                        "error_px": (error_px * 10.0).round() / 10.0,
                        "monitor": snap_hover.as_ref().map(|s| s.monitor.clone()),
                    },
                    "under_pointer": under_pointer,
                    "cursor_shape": snap_hover.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
                    "foreground": {
                        "before": format_fg(&fg_before),
                        "after": format_fg(&snap_hover.as_ref().and_then(|s| s.foreground.clone())),
                    },
                    "ui_changed": false,
                    "events": events,
                    "duration_ms": elapsed_ms(),
                });
                return Ok(ClosedLoopOutcome {
                    status: "aborted_human",
                    final_norm: (tx, ty),
                    report,
                });
            }
            let click_state = build_agent_state(
                "active",
                agent_name,
                explicit_provider,
                "Clicking",
                "MCP",
                true,
            );
            emit_notch_state(targets, &click_state, "tool", agent_name, Some("Clicking")).await;
            let button = parse_mouse_button(args["button"].as_str());
            let count = args["count"].as_u64().unwrap_or(1).clamp(1, 3) as u8;
            backend
                .apply(
                    state.last_obs_id,
                    Primitive::Click {
                        point: target_obs_pt,
                        button,
                        count,
                    },
                    cancel,
                )
                .await?;
            events.push(json!({ "t": elapsed_ms(), "kind": "click", "count": count }));
            if targets.enable_os_cursor {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }

        let snap_after = backend.sensor_snapshot();
        let fg_after = snap_after.as_ref().and_then(|s| s.foreground.clone());
        let post_hash = backend.capture_region_hash(actual_px, 48);
        let ui_changed = (pre_hash.is_some() && post_hash.is_some() && pre_hash != post_hash)
            || (fg_before != fg_after);

        let done_state = build_agent_state(
            "active",
            agent_name,
            explicit_provider,
            "Done",
            "MCP",
            false,
        );
        emit_notch_state(targets, &done_state, "tool", agent_name, Some("Done")).await;

        let report = json!({
            "status": "ok",
            "requested": { "monitor": req_mon, "x": tx, "y": ty, "phys": [target_px.0, target_px.1] },
            "actual": {
                "phys": [actual_px.0, actual_px.1],
                "error_px": (error_px * 10.0).round() / 10.0,
                "monitor": snap_after.as_ref().map(|s| s.monitor.clone()),
            },
            "under_pointer": under_pointer,
            "cursor_shape": snap_after.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
            "foreground": {
                "before": format_fg(&fg_before),
                "after": format_fg(&fg_after),
            },
            "ui_changed": ui_changed,
            "events": events,
            "duration_ms": elapsed_ms(),
        });

        return Ok(ClosedLoopOutcome {
            status: "ok",
            final_norm: (tx, ty),
            report,
        });
    }

    // Non-move/click actions (`drag`, `scroll`, `text`, `key`): check human override first,
    // delegate to `run_desktop_action`, and return the same structured JSON report.
    if backend.physical_input_since(started) {
        events.push(json!({ "t": elapsed_ms(), "kind": "aborted_human" }));
        let report = json!({
            "status": "aborted_human",
            "requested": { "action": action },
            "actual": Value::Null,
            "under_pointer": Value::Null,
            "cursor_shape": snap_before.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
            "foreground": { "before": format_fg(&fg_before), "after": format_fg(&fg_before) },
            "ui_changed": false,
            "events": events,
            "duration_ms": elapsed_ms(),
        });
        return Ok(ClosedLoopOutcome {
            status: "aborted_human",
            final_norm: (start_x, start_y),
            report,
        });
    }

    let center_px = norm_to_physical_rect(state.virtual_bounds, state.cur_x, state.cur_y);
    let pre_hash = backend.capture_region_hash(center_px, 64);
    let resolved_target_px = resolved_from_target.map(|(px, py, _)| (px, py));
    let (final_px, (nx, ny)) =
        run_desktop_action(backend, state, resolved_target_px, action, args).await?;
    events.push(json!({ "t": elapsed_ms(), "kind": action }));
    let post_hash = backend.capture_region_hash(final_px, 64);
    let snap_after = backend.sensor_snapshot();
    let fg_after = snap_after.as_ref().and_then(|s| s.foreground.clone());
    let ui_changed = (pre_hash.is_some() && post_hash.is_some() && pre_hash != post_hash)
        || (fg_before != fg_after);

    let report = json!({
        "status": "ok",
        "requested": { "action": action, "monitor": mon_id },
        "actual": {
            "phys": [final_px.0, final_px.1],
            "error_px": 0.0,
            "monitor": snap_after.as_ref().map(|s| s.monitor.clone()),
        },
        "under_pointer": backend.uia_element_at(final_px.0, final_px.1),
        "cursor_shape": snap_after.as_ref().map(|s| format!("{:?}", s.cursor_shape)),
        "foreground": {
            "before": format_fg(&fg_before),
            "after": format_fg(&fg_after),
        },
        "ui_changed": ui_changed,
        "events": events,
        "duration_ms": elapsed_ms(),
    });

    Ok(ClosedLoopOutcome {
        status: "ok",
        final_norm: (nx, ny),
        report,
    })
}

static LAST_UI_SPAWN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const UI_SPAWN_DEBOUNCE_MS: u64 = 5_000;

async fn ensure_notch_ui_running() {
    let addr = format!("127.0.0.1:{DEFAULT_BRIDGE_PORT}");
    if matches!(
        tokio::time::timeout(Duration::from_millis(150), TcpStream::connect(&addr)).await,
        Ok(Ok(_))
    ) {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_UI_SPAWN_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < UI_SPAWN_DEBOUNCE_MS {
        return;
    }
    if LAST_UI_SPAWN_MS
        .compare_exchange(
            last,
            now_ms,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = std::process::Command::new(exe);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = cmd.spawn();
    }
}

pub async fn serve_mcp() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ensure_notch_ui_running().await;
    let backend = desktop::platform_desktop()?;
    let journal = SessionJournal::open_default().map(Arc::new);
    serve_mcp_inner(
        backend,
        io::stdin(),
        io::stdout(),
        McpTargets::from_env(),
        journal,
        true,
    )
    .await
}

pub async fn serve_mcp_with<R, W>(
    backend: Arc<dyn DesktopBackend>,
    reader: R,
    writer: W,
    targets: McpTargets,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_mcp_inner(backend, reader, writer, targets, None, false).await
}

async fn serve_mcp_inner<R, W>(
    backend: Arc<dyn DesktopBackend>,
    reader: R,
    mut writer: W,
    targets: McpTargets,
    journal: Option<Arc<SessionJournal>>,
    auto_launch_ui: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = SessionGeometry::new();
    let mut session_agent_name: Option<String> = None;
    #[cfg(target_os = "windows")]
    let uia_shadow_cache = Arc::new(UiaShadowCache::new());

    let mut cursor_active = false;
    let mut os_cursor_swapped = false;
    let mut last_act_at = tokio::time::Instant::now();

    let mut notch_active = false;
    let mut last_notch_at = tokio::time::Instant::now();
    let mut last_active_agent = String::from("MCP Agent");
    let mut notch_cooldown_duration = targets.cooldown_duration;
    let mut cursor_restore_duration = targets.cursor_restore_duration;

    let mut last_blocked_seq = physical_mouse_blocked_seq();
    let mut last_esc_unlock_seq = double_esc_unlock_seq();
    let mut input_poll = tokio::time::interval(std::time::Duration::from_millis(50));
    input_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let stdin = BufReader::new(reader);
    let mut lines = stdin.lines();

    loop {
        let next_line = tokio::select! {
            res = lines.next_line() => match res? {
                Some(l) => l,
                None => break,
            },
            _ = tokio::time::sleep_until(last_notch_at + notch_cooldown_duration), if notch_active => {
                let standby = standby_agent_state();
                emit_notch_state(&targets, &standby, "done", &last_active_agent, None).await;
                notch_active = false;
                continue;
            },
            _ = tokio::time::sleep_until(last_act_at + cursor_restore_duration), if cursor_active => {
                if targets.enable_os_cursor {
                    set_os_mouse_lock(false);
                    restore_system_cursor();
                }
                send_cursor_udp(targets.cursor_udp_addr.as_deref(), "hide").await;
                let idle = idle_agent_state();
                emit_notch_state(&targets, &idle, "timeout", &last_active_agent, None).await;
                cursor_active = false;
                os_cursor_swapped = false;
                notch_active = false;
                continue;
            },
            _ = input_poll.tick(), if cursor_active => {
                let blocked = physical_mouse_blocked_seq();
                if blocked != last_blocked_seq {
                    last_blocked_seq = blocked;
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let mut warn = build_agent_state("active", &last_active_agent, None, "", "medium", false);
                    if let Some(obj) = warn.as_object_mut() {
                        obj.insert("lockWarningAt".to_string(), serde_json::json!(now_ms));
                        if targets.enable_os_cursor {
                            obj.insert("mouseLocked".to_string(), serde_json::json!(true));
                        }
                    }
                    push_bridge_state(targets.bridge_addr.as_deref(), &warn).await;
                }
                let esc = double_esc_unlock_seq();
                if esc != last_esc_unlock_seq {
                    last_esc_unlock_seq = esc;
                    if targets.enable_os_cursor {
                        set_os_mouse_lock(false);
                        restore_system_cursor();
                    }
                    send_cursor_udp(targets.cursor_udp_addr.as_deref(), "hide").await;
                    let idle = idle_agent_state();
                    push_bridge_state(targets.bridge_addr.as_deref(), &idle).await;
                    cursor_active = false;
                    os_cursor_swapped = false;
                    notch_active = false;
                }
                continue;
            }
        };

        let line = next_line;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        let response = match method {
            "initialize" => {
                if let Some(client_name) = req["params"]["clientInfo"]["name"].as_str() {
                    if let Some(clean) = sanitize_agent_name(client_name) {
                        session_agent_name = Some(clean);
                    }
                }
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "gitdive", "version": "1.0.0" }
                    }
                }))
            }
            "notifications/initialized" => None,
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "desktop_observe",
                            "description": "Capture a PNG screenshot and display geometry. Optionally filter by monitor_id, max_size, or crop a region (normalized rect or around_pointer).",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "monitor_id": { "type": "string" },
                                    "max_size": { "type": "integer" },
                                    "region": {
                                        "type": "object",
                                        "properties": {
                                            "around_pointer": { "type": "boolean" },
                                            "radius": { "type": "integer" },
                                            "x": { "type": "number" },
                                            "y": { "type": "number" },
                                            "width": { "type": "number" },
                                            "height": { "type": "number" }
                                        }
                                    }
                                }
                            }
                        },
                        {
                            "name": "desktop_uia",
                            "description": "Inspect clickable UI elements (name, type, exact normalized x/y) via fast in-process Windows UI Automation.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "target": { "type": "string", "enum": ["active", "taskbar", "desktop"] },
                                    "monitor": { "type": "string", "description": "Optional monitor id (e.g. \\\\.\\DISPLAY1) to filter elements." }
                                }
                            }
                        },
                        {
                            "name": "desktop_locate",
                            "description": "Locate UI elements by name, control_type, or automation_id via in-process Windows UI Automation. Returns physical center, normalized x/y, rect, and monitor.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "control_type": { "type": "string" },
                                    "automation_id": { "type": "string" },
                                    "scope": { "type": "string", "enum": ["active", "taskbar", "desktop", "all"] },
                                    "monitor": { "type": "string", "description": "Optional monitor id (e.g. \\\\.\\DISPLAY1). When provided without scope, scope defaults to \"all\"." },
                                    "max_results": { "type": "integer" }
                                }
                            }
                        },
                        {
                            "name": "desktop_stop",
                            "description": "End the active GitDive desktop session, unlock physical mouse input, restore the system cursor, and hide the Notch.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {}
                            }
                        },
                        {
                            "name": "desktop_events",
                            "description": "Pull sensor events (foreground changes, cursor shape changes, human mouse override) since a sequence number.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "since_seq": { "type": "integer" }
                                }
                            }
                        },
                        {
                            "name": "desktop_act",
                            "description": "Closed-loop desktop control (move, click, drag, scroll, text, key). Measures actual pointer position, aborts on human override, supports semantic UIA targeting and expect verification, and returns a structured JSON report.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "action": { "type": "string", "enum": ["move", "click", "drag", "scroll", "text", "key"] },
                                    "monitor": { "type": "string", "description": "Optional monitor id (e.g. \\\\.\\DISPLAY1) so x/y are relative to that monitor." },
                                    "x": { "type": "number" },
                                    "y": { "type": "number" },
                                    "to_x": { "type": "number" },
                                    "to_y": { "type": "number" },
                                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                    "count": { "type": "integer" },
                                    "delta": { "type": "integer" },
                                    "text": { "type": "string" },
                                    "chord": { "type": "array", "items": { "type": "string" } },
                                    "target": {
                                        "type": "object",
                                        "description": "Semantic UIA target (overrides x/y): { uia_name, control_type, automation_id, scope }."
                                    },
                                    "expect": {
                                        "type": "object",
                                        "description": "Expected UIA element under pointer before clicking: { name, control_type }."
                                    },
                                    "verify": { "type": "string", "enum": ["none", "pointer", "element", "visual"] },
                                    "agent_name": { "type": "string", "description": "Optional calling agent display name shown in Notch." },
                                    "provider": { "type": "string", "enum": ["gemini", "claude", "openai"], "description": "Optional provider icon override." },
                                    "session_duration_secs": { "type": "integer", "minimum": 10, "description": "Optional session duration in seconds (minimum 10) for how long the Notch/cursor session stays active before timing out." }
                                },
                                "required": ["action"]
                            }
                        },
                        {
                            "name": "desktop_snapshot",
                            "description": "Capture a cached UIA Shadow-DOM snapshot of a window (defaults to foreground window) with deterministic element IDs and optional Win32 child control enumeration.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "hwnd": { "type": "integer", "description": "Target window handle (optional; defaults to foreground window)." },
                                    "max_elements": { "type": "integer", "description": "Maximum UIA elements to capture (optional; default 250)." },
                                    "force_refresh": { "type": "boolean", "description": "Bypass TTL cache and re-walk the UIA tree." },
                                    "include_win32": { "type": "boolean", "description": "Also enumerate legacy Win32 child controls via win32_msg." }
                                }
                            }
                        },
                        {
                            "name": "desktop_invoke",
                            "description": "Directly invoke a UIA pattern (invoke, set_value, toggle, select) on a cached element ID without moving the mouse cursor.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "hwnd": { "type": "integer", "description": "Target window handle." },
                                    "element_id": { "type": "integer", "description": "1-based element ID from desktop_snapshot." },
                                    "action": { "type": "string", "enum": ["invoke", "set_value", "toggle", "select"] },
                                    "value": { "type": "string", "description": "Text value when action is 'set_value'." }
                                },
                                "required": ["hwnd", "element_id", "action"]
                            }
                        },
                        {
                            "name": "desktop_batch",
                            "description": "Execute a fail-fast sequence of up to 25 desktop steps (invoke, set_value, toggle, select, sleep_ms) guarded by foreground window checks and expectations.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "steps": {
                                        "type": "array",
                                        "maxItems": 25,
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "action": { "type": "string" },
                                                "target_id": { "type": "integer" },
                                                "value": { "type": "string" },
                                                "x": { "type": "number" },
                                                "y": { "type": "number" },
                                                "expect": { "type": "object" }
                                            },
                                            "required": ["action"]
                                        }
                                    },
                                    "initial_hwnd": { "type": "integer", "description": "Expected foreground HWND (defaults to current foreground window)." },
                                    "allow_window_change": { "type": "boolean", "description": "Allow foreground window changes between steps." }
                                },
                                "required": ["steps"]
                            }
                        },
                        {
                            "name": "desktop_workflow",
                            "description": "Manage persistent desktop automation workflows (save, load, list, delete, record_outcome).",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "op": { "type": "string", "enum": ["save", "load", "list", "delete", "record_outcome"] },
                                    "id": { "type": "string", "description": "Workflow ID (for load, delete, record_outcome)." },
                                    "workflow": { "type": "object", "description": "Workflow document (for save)." },
                                    "ok": { "type": "boolean", "description": "Outcome flag (for record_outcome)." }
                                },
                                "required": ["op"]
                            }
                        },
                        {
                            "name": "desktop_ocr",
                            "description": "Run OCR or optional OmniParser V2 UI element detection on a captured screenshot.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "endpoint": { "type": "string", "description": "Optional OmniParser V2 HTTP endpoint (https or loopback http only)." },
                                    "monitor_id": { "type": "string", "description": "Optional monitor ID to capture." },
                                    "max_size": { "type": "integer", "description": "Optional maximum image dimension." }
                                }
                            }
                        }
                    ]
                }
            })),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("");
                let args = &req["params"]["arguments"];
                let result = match name {
                    "desktop_observe" => {
                        if auto_launch_ui {
                            ensure_notch_ui_running().await;
                        }
                        if args["max_size"].as_u64() == Some(0) {
                            json!({ "isError": true, "content": [{ "type": "text", "text": "Invalid input: max_size 0x0" }] })
                        } else {
                            let max_size = args["max_size"].as_u64().map(|v| {
                                let clamped = v.min(u64::from(u32::MAX)) as u32;
                                (clamped, clamped)
                            });
                            let region_obj = args.get("region").filter(|r| r.is_object());
                            let req = CaptureRequest {
                                monitor_id: args["monitor_id"].as_str().map(String::from),
                                max_size: if region_obj.is_some() { None } else { max_size },
                            };
                            match backend.observe(req).await {
                                Ok(obs) => {
                                    apply_observation_state(&obs, backend.as_ref(), &mut state);
                                    let mut capture_bounds = obs.bounds;
                                    let cropped = region_obj.and_then(|reg| {
                                        let fw = obs.frame.width();
                                        let fh = obs.frame.height();
                                        if reg["around_pointer"].as_bool().unwrap_or(false) {
                                            let p = obs.pointer.as_ref()?;
                                            let (px, py) = p.point.to_pixel(obs.bounds).ok()?;
                                            let r = reg["radius"]
                                                .as_u64()
                                                .unwrap_or(120)
                                                .clamp(16, 600)
                                                as u32;
                                            let cx = (px - obs.bounds.x)
                                                .clamp(0, fw.saturating_sub(1) as i32)
                                                as u32;
                                            let cy = (py - obs.bounds.y)
                                                .clamp(0, fh.saturating_sub(1) as i32)
                                                as u32;
                                            let rx = cx.saturating_sub(r).min(fw.saturating_sub(1));
                                            let ry = cy.saturating_sub(r).min(fh.saturating_sub(1));
                                            let rw = (r * 2).min(fw.saturating_sub(rx)).max(1);
                                            let rh = (r * 2).min(fh.saturating_sub(ry)).max(1);
                                            capture_bounds = Rect {
                                                x: obs.bounds.x + rx as i32,
                                                y: obs.bounds.y + ry as i32,
                                                width: rw,
                                                height: rh,
                                            };
                                            Some(
                                                image::imageops::crop_imm(
                                                    obs.frame.as_ref(),
                                                    rx,
                                                    ry,
                                                    rw,
                                                    rh,
                                                )
                                                .to_image(),
                                            )
                                        } else {
                                            let rx = (reg["x"]
                                                .as_f64()
                                                .unwrap_or(0.0)
                                                .clamp(0.0, 1.0)
                                                * fw as f64)
                                                .round()
                                                as u32;
                                            let ry = (reg["y"]
                                                .as_f64()
                                                .unwrap_or(0.0)
                                                .clamp(0.0, 1.0)
                                                * fh as f64)
                                                .round()
                                                as u32;
                                            let rw = (reg["width"]
                                                .as_f64()
                                                .unwrap_or(1.0)
                                                .clamp(0.01, 1.0)
                                                * fw as f64)
                                                .round()
                                                as u32;
                                            let rh = (reg["height"]
                                                .as_f64()
                                                .unwrap_or(1.0)
                                                .clamp(0.01, 1.0)
                                                * fh as f64)
                                                .round()
                                                as u32;
                                            let rx = rx.min(fw.saturating_sub(1));
                                            let ry = ry.min(fh.saturating_sub(1));
                                            let rw = rw.min(fw.saturating_sub(rx)).max(1);
                                            let rh = rh.min(fh.saturating_sub(ry)).max(1);
                                            capture_bounds = Rect {
                                                x: obs.bounds.x + rx as i32,
                                                y: obs.bounds.y + ry as i32,
                                                width: rw,
                                                height: rh,
                                            };
                                            Some(
                                                image::imageops::crop_imm(
                                                    obs.frame.as_ref(),
                                                    rx,
                                                    ry,
                                                    rw,
                                                    rh,
                                                )
                                                .to_image(),
                                            )
                                        }
                                    });
                                    let resized = if region_obj.is_some() {
                                        if let Some((mw, mh)) = max_size {
                                            let src = cropped
                                                .as_ref()
                                                .unwrap_or_else(|| obs.frame.as_ref());
                                            if src.width() > mw || src.height() > mh {
                                                let scale = (f64::from(mw)
                                                    / f64::from(src.width()))
                                                .min(f64::from(mh) / f64::from(src.height()));
                                                let scaled = |n| {
                                                    (f64::from(n) * scale).round().max(1.0) as u32
                                                };
                                                Some(image::imageops::resize(
                                                    src,
                                                    scaled(src.width()),
                                                    scaled(src.height()),
                                                    image::imageops::FilterType::Triangle,
                                                ))
                                            } else {
                                                cropped
                                            }
                                        } else {
                                            cropped
                                        }
                                    } else {
                                        cropped
                                    };
                                    let img_ref =
                                        resized.as_ref().unwrap_or_else(|| obs.frame.as_ref());
                                    let mut png = Vec::new();
                                    let _ = PngEncoder::new(&mut png).write_image(
                                        img_ref.as_raw(),
                                        img_ref.width(),
                                        img_ref.height(),
                                        ExtendedColorType::Rgba8,
                                    );
                                    let b64 = STANDARD.encode(png);
                                    let vb = state.virtual_bounds;
                                    let vw = vb.width.max(1) as f64;
                                    let vh = vb.height.max(1) as f64;
                                    let vx = vb.x as f64;
                                    let vy = vb.y as f64;
                                    let monitors_json: Vec<Value> = obs
                                        .monitors
                                        .iter()
                                        .map(|m| {
                                            json!({
                                                "id": m.id,
                                                "primary": m.primary,
                                                "scale_factor": m.scale_factor,
                                                "bounds": { "x": m.bounds.x, "y": m.bounds.y, "width": m.bounds.width, "height": m.bounds.height },
                                                "norm_bounds": {
                                                    "x": (m.bounds.x as f64 - vx) / vw,
                                                    "y": (m.bounds.y as f64 - vy) / vh,
                                                    "width": m.bounds.width as f64 / vw,
                                                    "height": m.bounds.height as f64 / vh,
                                                }
                                            })
                                        })
                                        .collect();
                                    let snap = backend.sensor_snapshot();
                                    let pointer_phys = obs
                                        .pointer
                                        .as_ref()
                                        .and_then(|p| p.point.to_pixel(obs.bounds).ok())
                                        .or_else(|| snap.as_ref().map(|s| s.phys));
                                    let pointer_json = pointer_phys.map(|(px, py)| {
                                        let (nx, ny) = NormPoint::from_pixel(vb, px, py)
                                            .map(|p| (p.x, p.y))
                                            .unwrap_or_else(|_| phys_to_norm_unclamped(vb, px, py));
                                        let mon = obs
                                            .monitors
                                            .iter()
                                            .find(|m| m.bounds.contains(px, py))
                                            .map(|m| m.id.clone())
                                            .or_else(|| snap.as_ref().map(|s| s.monitor.clone()));
                                        let mut obj = json!({
                                            "x": nx,
                                            "y": ny,
                                            "phys": [px, py],
                                        });
                                        if let Some(m) = mon {
                                            obj["monitor"] = json!(m);
                                        }
                                        obj
                                    });
                                    let meta = json!({
                                        "virtual_bounds": { "x": vb.x, "y": vb.y, "width": vb.width, "height": vb.height },
                                        "capture_bounds": { "x": capture_bounds.x, "y": capture_bounds.y, "width": capture_bounds.width, "height": capture_bounds.height },
                                        "image_size": { "width": img_ref.width(), "height": img_ref.height() },
                                        "monitor_count": obs.monitors.len(),
                                        "monitors": monitors_json,
                                        "pointer": pointer_json,
                                        "active_window": obs.active_window.as_ref().map(|w| json!({ "title": w.title, "app": w.app })),
                                    });
                                    json!({
                                        "content": [
                                            { "type": "text", "text": meta.to_string() },
                                            { "type": "image", "data": b64, "mimeType": "image/png" }
                                        ]
                                    })
                                }
                                Err(e) => {
                                    json!({ "isError": true, "content": [{ "type": "text", "text": e.to_string() }] })
                                }
                            }
                        }
                    }
                    "desktop_uia" => {
                        if state.last_obs_id == 0 {
                            if let Ok(obs) = backend.observe(CaptureRequest::default()).await {
                                apply_observation_state(&obs, backend.as_ref(), &mut state);
                            }
                        }
                        let target = args["target"].as_str().unwrap_or("active");
                        let monitor = args["monitor"].as_str();
                        let items =
                            backend.uia_locate_in_monitor(None, None, None, target, monitor, 40);
                        let out: Vec<Value> = items
                            .into_iter()
                            .map(|el| {
                                let (nx, ny) = phys_to_norm_unclamped(
                                    state.virtual_bounds,
                                    el.center[0],
                                    el.center[1],
                                );
                                json!({
                                    "name": el.name,
                                    "control_type": el.control_type,
                                    "automation_id": el.automation_id,
                                    "x": el.center[0],
                                    "y": el.center[1],
                                    "w": el.rect[2] - el.rect[0],
                                    "h": el.rect[3] - el.rect[1],
                                    "rect": el.rect,
                                    "norm_x": nx,
                                    "norm_y": ny,
                                    "monitor": el.monitor,
                                    "is_enabled": el.is_enabled,
                                })
                            })
                            .collect();
                        json!({ "content": [{ "type": "text", "text": Value::Array(out).to_string() }] })
                    }
                    "desktop_locate" => {
                        if state.last_obs_id == 0 {
                            if let Ok(obs) = backend.observe(CaptureRequest::default()).await {
                                apply_observation_state(&obs, backend.as_ref(), &mut state);
                            }
                        }
                        let q_name = args["name"].as_str();
                        let q_type = args["control_type"].as_str();
                        let q_aid = args["automation_id"].as_str();
                        let monitor = args["monitor"].as_str();
                        let default_scope = if monitor.is_some() { "all" } else { "active" };
                        let scope = args["scope"].as_str().unwrap_or(default_scope);
                        let max_results =
                            args["max_results"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
                        let items = backend.uia_locate_in_monitor(
                            q_name,
                            q_type,
                            q_aid,
                            scope,
                            monitor,
                            max_results,
                        );
                        let out: Vec<Value> = items
                            .into_iter()
                            .map(|el| {
                                let (nx, ny) = phys_to_norm_unclamped(
                                    state.virtual_bounds,
                                    el.center[0],
                                    el.center[1],
                                );
                                json!({
                                    "name": el.name,
                                    "control_type": el.control_type,
                                    "automation_id": el.automation_id,
                                    "rect": el.rect,
                                    "center": el.center,
                                    "norm_x": nx,
                                    "norm_y": ny,
                                    "monitor": el.monitor,
                                    "is_enabled": el.is_enabled,
                                    "has_keyboard_focus": el.has_keyboard_focus,
                                })
                            })
                            .collect();
                        json!({ "content": [{ "type": "text", "text": json!({ "count": out.len(), "elements": out }).to_string() }] })
                    }
                    "desktop_events" => {
                        let since_seq = args["since_seq"].as_u64().unwrap_or(0);
                        let (evts, next_seq) = backend.sensor_events_since(since_seq);
                        json!({ "content": [{ "type": "text", "text": json!({ "events": evts, "next_seq": next_seq }).to_string() }] })
                    }
                    "desktop_act" => {
                        if auto_launch_ui {
                            ensure_notch_ui_running().await;
                        }
                        if let Some(secs) = args["session_duration_secs"].as_u64() {
                            let dur = Duration::from_secs(secs.max(MIN_SESSION_SECS));
                            notch_cooldown_duration = dur;
                            cursor_restore_duration = dur;
                        }
                        let action = args["action"].as_str().unwrap_or("");
                        let is_known_action = matches!(
                            action,
                            "move" | "click" | "drag" | "scroll" | "text" | "key"
                        );
                        if !is_known_action {
                            json!({ "isError": true, "content": [{ "type": "text", "text": "Invalid input: Unknown action" }] })
                        } else {
                            if state.last_obs_id == 0 {
                                if let Ok(obs) = backend.observe(CaptureRequest::default()).await {
                                    apply_observation_state(&obs, backend.as_ref(), &mut state);
                                }
                            }

                            let args_name = args["agent_name"].as_str().or_else(|| args["agent"].as_str());
                            let env_name = std::env::var("GITDIVE_AGENT_NAME").ok();
                            let agent_name = resolve_agent_identity(
                                args_name,
                                session_agent_name.as_deref(),
                                env_name.as_deref(),
                            );
                            let explicit_provider = args["provider"].as_str();
                            let label = action_label(action);

                            let mut active_state = build_agent_state(
                                "active",
                                &agent_name,
                                explicit_provider,
                                label,
                                "MCP",
                                true,
                            );
                            if targets.enable_os_cursor {
                                set_os_mouse_lock(true);
                                active_state["mouseLocked"] = json!(true);
                            }
                            emit_notch_state(
                                &targets,
                                &active_state,
                                "tool",
                                &agent_name,
                                Some(label),
                            )
                            .await;
                            notch_active = true;
                            last_notch_at = tokio::time::Instant::now();
                            last_active_agent = agent_name.clone();

                            let is_pointer_action =
                                matches!(action, "move" | "click" | "drag" | "scroll");
                            if is_pointer_action {
                                if !cursor_active {
                                    os_cursor_swapped = if targets.enable_os_cursor {
                                        set_agent_cursor()
                                    } else {
                                        false
                                    };
                                    cursor_active = true;
                                }
                                last_act_at = tokio::time::Instant::now();
                                if !os_cursor_swapped {
                                    if let Some((nx, ny)) = target_norm_for_action(
                                        action,
                                        args,
                                        &state.monitors_norm,
                                        state.cur_x,
                                        state.cur_y,
                                    ) {
                                        let (px, py) =
                                            norm_to_physical_rect(state.virtual_bounds, nx, ny);
                                        send_cursor_udp(
                                            targets.cursor_udp_addr.as_deref(),
                                            &format!("move:{px}:{py}"),
                                        )
                                        .await;
                                    }
                                }
                            }

                            let mut res = execute_closed_loop_action(
                                backend.as_ref(),
                                &targets,
                                &agent_name,
                                explicit_provider,
                                &mut state,
                                action,
                                args,
                            )
                            .await;

                            if matches!(res, Err(DesktopError::StaleObservation(_))) {
                                match backend.observe(CaptureRequest::default()).await {
                                    Ok(obs) => {
                                        apply_observation_state(&obs, backend.as_ref(), &mut state);
                                        res = execute_closed_loop_action(
                                            backend.as_ref(),
                                            &targets,
                                            &agent_name,
                                            explicit_provider,
                                            &mut state,
                                            action,
                                            args,
                                        )
                                        .await;
                                    }
                                    Err(err) => res = Err(err),
                                }
                            }

                            match res {
                                Ok(outcome) => {
                                    if targets.enable_os_cursor {
                                        set_os_mouse_lock(false);
                                    }
                                    let (nx, ny) = outcome.final_norm;
                                    state.cur_x = nx;
                                    state.cur_y = ny;
                                    last_notch_at = tokio::time::Instant::now();
                                    if is_pointer_action {
                                        last_act_at = tokio::time::Instant::now();
                                        if !os_cursor_swapped {
                                            let (px, py) =
                                                norm_to_physical_rect(state.virtual_bounds, nx, ny);
                                            send_cursor_udp(
                                                targets.cursor_udp_addr.as_deref(),
                                                &format!("move:{px}:{py}"),
                                            )
                                            .await;
                                        }
                                    }
                                    let now_ms = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(0);
                                    let mut waiting_state = build_agent_state(
                                        "waiting",
                                        &agent_name,
                                        explicit_provider,
                                        "Waiting",
                                        "",
                                        false,
                                    );
                                    waiting_state["mouseLocked"] = json!(false);
                                    waiting_state["waitingSince"] = json!(now_ms);
                                    emit_notch_state(
                                        &targets,
                                        &waiting_state,
                                        "waiting",
                                        &agent_name,
                                        None,
                                    )
                                    .await;
                                    if let Some(ref j) = journal {
                                        j.append(&json!({
                                            "tool": "desktop_act",
                                            "action": action,
                                            "status": outcome.status,
                                            "report": outcome.report,
                                        }));
                                    }
                                    json!({ "content": [{ "type": "text", "text": outcome.report.to_string() }] })
                                }
                                Err(e) => {
                                    if targets.enable_os_cursor {
                                        set_os_mouse_lock(false);
                                    }
                                    let standby = standby_agent_state();
                                    emit_notch_state(
                                        &targets,
                                        &standby,
                                        "done",
                                        &agent_name,
                                        None,
                                    )
                                    .await;
                                    notch_active = false;
                                    if cursor_active {
                                        send_cursor_udp(targets.cursor_udp_addr.as_deref(), "hide")
                                            .await;
                                        if targets.enable_os_cursor {
                                            restore_system_cursor();
                                        }
                                        cursor_active = false;
                                        os_cursor_swapped = false;
                                    }
                                    json!({ "isError": true, "content": [{ "type": "text", "text": e.to_string() }] })
                                }
                            }
                        }
                    }
                    "desktop_stop" => {
                        if targets.enable_os_cursor {
                            set_os_mouse_lock(false);
                            restore_system_cursor();
                        }
                        send_cursor_udp(targets.cursor_udp_addr.as_deref(), "hide").await;
                        let idle = idle_agent_state();
                        emit_notch_state(&targets, &idle, "stop", &last_active_agent, None).await;
                        notch_active = false;
                        cursor_active = false;
                        os_cursor_swapped = false;
                        json!({ "content": [{ "type": "text", "text": "{\"status\":\"stopped\"}" }] })
                    }
                    "desktop_snapshot" => handle_desktop_snapshot(
                        #[cfg(target_os = "windows")]
                        Arc::clone(&uia_shadow_cache),
                        args,
                    )
                    .await,
                    "desktop_invoke" => handle_desktop_invoke(args).await,
                    "desktop_batch" => handle_desktop_batch(args).await,
                    "desktop_workflow" => handle_desktop_workflow(args),
                    "desktop_ocr" => handle_desktop_ocr(backend.as_ref(), &mut state, args).await,
                    _ => json!({ "isError": true, "content": [{ "type": "text", "text": "Unknown tool" }] }),
                };
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            _ => id.map(|id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "Method not found" }
                })
            }),
        };

        if let Some(resp) = response {
            let mut out = serde_json::to_vec(&resp)?;
            out.push(b'\n');
            writer.write_all(&out).await?;
            writer.flush().await?;
        }
    }

    if notch_active {
        let standby = standby_agent_state();
        emit_notch_state(&targets, &standby, "done", &last_active_agent, None).await;
    }
    if cursor_active {
        send_cursor_udp(targets.cursor_udp_addr.as_deref(), "hide").await;
        if targets.enable_os_cursor {
            restore_system_cursor();
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn foreground_window_info() -> (u64, String) {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return (0, String::new());
    }
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    let title = if len > 0 {
        let mut buf = vec![0u16; (len as usize).saturating_add(1)];
        let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if copied > 0 {
            String::from_utf16_lossy(&buf[..copied as usize])
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    (hwnd as usize as u64, title)
}

#[cfg(target_os = "windows")]
fn parse_invoke_action(action: &str, value: Option<&str>) -> Result<InvokeAction, String> {
    match action {
        "invoke" => Ok(InvokeAction::Invoke),
        "set_value" => Ok(InvokeAction::SetValue(value.unwrap_or("").to_string())),
        "toggle" => Ok(InvokeAction::Toggle),
        "select" => Ok(InvokeAction::Select),
        other => Err(format!(
            "unsupported desktop_invoke action '{other}'; expected invoke, set_value, toggle, or select"
        )),
    }
}

#[cfg(target_os = "windows")]
struct LiveBatchExecutor {
    target_hwnd: u64,
}

#[cfg(target_os = "windows")]
impl BatchExecutor for LiveBatchExecutor {
    fn current_window(&mut self) -> (u64, String) {
        foreground_window_info()
    }

    fn check_expect(&mut self, expect: &BatchExpect) -> Result<(), String> {
        let (hwnd, title) = foreground_window_info();
        if let Some(expected_hwnd) = expect.window_hwnd {
            if hwnd != expected_hwnd {
                return Err(format!(
                    "expected foreground hwnd {expected_hwnd}, got {hwnd} ({title:?})"
                ));
            }
        }
        if let Some(substr) = &expect.window_title_contains {
            if !title.contains(substr) {
                return Err(format!(
                    "expected foreground title containing {substr:?}, got {title:?}"
                ));
            }
        }
        Ok(())
    }

    fn run_step(&mut self, step: &BatchStep) -> Result<(), String> {
        match step.action.as_str() {
            "invoke" | "set_value" | "toggle" | "select" => {
                let target_id = step.target_id.ok_or_else(|| {
                    format!("step action '{}' requires target_id", step.action)
                })?;
                let hwnd = step
                    .expect
                    .as_ref()
                    .and_then(|e| e.window_hwnd)
                    .unwrap_or(self.target_hwnd);
                let invoke_action =
                    parse_invoke_action(&step.action, step.value.as_deref())?;
                uia_cache::invoke_element(hwnd, target_id, invoke_action).map(|_| ())
            }
            "sleep_ms" => {
                let ms = step
                    .value
                    .as_deref()
                    .unwrap_or("0")
                    .trim()
                    .parse::<u64>()
                    .map_err(|e| format!("invalid sleep_ms value: {e}"))?;
                std::thread::sleep(Duration::from_millis(ms.min(10_000)));
                Ok(())
            }
            other => Err(format!(
                "unsupported batch step action '{other}'; expected invoke, set_value, toggle, select, or sleep_ms"
            )),
        }
    }
}

fn mcp_json_ok(val: &Value) -> Value {
    let text = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn mcp_err(msg: impl Into<String>) -> Value {
    json!({ "isError": true, "content": [{ "type": "text", "text": msg.into() }] })
}

#[cfg(target_os = "windows")]
async fn handle_desktop_snapshot(cache: Arc<UiaShadowCache>, args: &Value) -> Value {
    let explicit_hwnd = args["hwnd"].as_u64();
    let max_elements = args["max_elements"]
        .as_u64()
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
        .unwrap_or(0);
    let force_refresh = args["force_refresh"].as_bool().unwrap_or(false);
    let include_win32 = args["include_win32"].as_bool().unwrap_or(false);

    let res = tokio::task::spawn_blocking(move || {
        let hwnd = explicit_hwnd.unwrap_or_else(|| foreground_window_info().0);
        if hwnd == 0 {
            return Err("no foreground window found and no hwnd provided".to_string());
        }
        let tree = cache.snapshot(hwnd, max_elements, force_refresh)?;
        let mut out = serde_json::to_value(&tree)
            .map_err(|e| format!("failed to serialize snapshot: {e}"))?;
        if include_win32 {
            if let Some(obj) = out.as_object_mut() {
                match win32_msg::list_child_controls(hwnd) {
                    Ok(controls) => {
                        obj.insert(
                            "win32_controls".to_string(),
                            serde_json::to_value(controls).unwrap_or(Value::Array(vec![])),
                        );
                    }
                    Err(e) => {
                        obj.insert("win32_controls_error".to_string(), Value::String(e));
                    }
                }
            }
        }
        Ok(out)
    })
    .await;

    match res {
        Ok(Ok(val)) => mcp_json_ok(&val),
        Ok(Err(e)) => mcp_err(e),
        Err(e) => mcp_err(format!("snapshot task failed: {e}")),
    }
}

#[cfg(not(target_os = "windows"))]
async fn handle_desktop_snapshot(_args: &Value) -> Value {
    mcp_err("desktop_snapshot is only supported on Windows")
}

#[cfg(target_os = "windows")]
async fn handle_desktop_invoke(args: &Value) -> Value {
    let Some(hwnd) = args["hwnd"].as_u64() else {
        return mcp_err("missing required integer parameter: hwnd");
    };
    let Some(element_id) = args["element_id"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
    else {
        return mcp_err("missing or invalid required integer parameter: element_id");
    };
    let Some(action_str) = args["action"].as_str() else {
        return mcp_err("missing required string parameter: action");
    };
    let invoke_action = match parse_invoke_action(action_str, args["value"].as_str()) {
        Ok(a) => a,
        Err(e) => return mcp_err(e),
    };

    let res = tokio::task::spawn_blocking(move || {
        uia_cache::invoke_element(hwnd, element_id, invoke_action)
    })
    .await;

    match res {
        Ok(Ok(detail)) => mcp_json_ok(&json!({ "status": "ok", "detail": detail })),
        Ok(Err(e)) => mcp_err(e),
        Err(e) => mcp_err(format!("invoke task failed: {e}")),
    }
}

#[cfg(not(target_os = "windows"))]
async fn handle_desktop_invoke(_args: &Value) -> Value {
    mcp_err("desktop_invoke is only supported on Windows")
}

#[cfg(target_os = "windows")]
async fn handle_desktop_batch(args: &Value) -> Value {
    let steps: Vec<BatchStep> = match args.get("steps") {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(s) => s,
            Err(e) => return mcp_err(format!("invalid steps array: {e}")),
        },
        None => return mcp_err("missing required array parameter: steps"),
    };
    let explicit_hwnd = args["initial_hwnd"].as_u64();
    let allow_window_change = args["allow_window_change"].as_bool().unwrap_or(false);

    let res = tokio::task::spawn_blocking(move || {
        let initial_hwnd = explicit_hwnd.unwrap_or_else(|| foreground_window_info().0);
        let mut exec = LiveBatchExecutor {
            target_hwnd: initial_hwnd,
        };
        batch::execute_batch(&steps, initial_hwnd, allow_window_change, &mut exec)
    })
    .await;

    match res {
        Ok(report) => match serde_json::to_value(&report) {
            Ok(val) => mcp_json_ok(&val),
            Err(e) => mcp_err(format!("failed to serialize batch report: {e}")),
        },
        Err(e) => mcp_err(format!("batch task failed: {e}")),
    }
}

#[cfg(not(target_os = "windows"))]
async fn handle_desktop_batch(_args: &Value) -> Value {
    mcp_err("desktop_batch is only supported on Windows")
}

fn handle_desktop_workflow(args: &Value) -> Value {
    let Some(op) = args["op"].as_str() else {
        return mcp_err("missing required string parameter: op");
    };
    let store = WorkflowStore::open_default();
    match op {
        "save" => {
            let Some(wf_val) = args.get("workflow") else {
                return mcp_err("op 'save' requires 'workflow' object");
            };
            let mut wf: Workflow = match serde_json::from_value(wf_val.clone()) {
                Ok(w) => w,
                Err(e) => return mcp_err(format!("invalid workflow object: {e}")),
            };
            if wf.id.trim().is_empty() {
                wf.id = sanitize_id(&wf.name);
            }
            if wf.updated_at_ms == 0 {
                wf.updated_at_ms = now_epoch_ms();
            }
            match store.save(&wf) {
                Ok(path) => mcp_json_ok(&json!({
                    "status": "saved",
                    "path": path.to_string_lossy(),
                    "workflow": wf,
                })),
                Err(e) => mcp_err(e.to_string()),
            }
        }
        "load" => {
            let Some(id) = args["id"].as_str() else {
                return mcp_err("op 'load' requires 'id' string");
            };
            match store.load(id) {
                Ok(wf) => match serde_json::to_value(&wf) {
                    Ok(v) => mcp_json_ok(&v),
                    Err(e) => mcp_err(e.to_string()),
                },
                Err(e) => mcp_err(e.to_string()),
            }
        }
        "list" => match store.list() {
            Ok(list) => match serde_json::to_value(&list) {
                Ok(v) => mcp_json_ok(&json!({ "workflows": v })),
                Err(e) => mcp_err(e.to_string()),
            },
            Err(e) => mcp_err(e.to_string()),
        },
        "delete" => {
            let Some(id) = args["id"].as_str() else {
                return mcp_err("op 'delete' requires 'id' string");
            };
            match store.delete(id) {
                Ok(()) => mcp_json_ok(&json!({ "status": "deleted", "id": id })),
                Err(e) => mcp_err(e.to_string()),
            }
        }
        "record_outcome" => {
            let Some(id) = args["id"].as_str() else {
                return mcp_err("op 'record_outcome' requires 'id' string");
            };
            let Some(ok) = args["ok"].as_bool() else {
                return mcp_err("op 'record_outcome' requires boolean 'ok'");
            };
            match store.record_outcome(id, ok) {
                Ok(wf) => match serde_json::to_value(&wf) {
                    Ok(v) => mcp_json_ok(&v),
                    Err(e) => mcp_err(e.to_string()),
                },
                Err(e) => mcp_err(e.to_string()),
            }
        }
        other => mcp_err(format!(
            "unknown desktop_workflow op '{other}'; expected save, load, list, delete, or record_outcome"
        )),
    }
}

#[cfg(target_os = "windows")]
async fn handle_desktop_ocr(
    backend: &dyn DesktopBackend,
    state: &mut SessionGeometry,
    args: &Value,
) -> Value {
    let endpoint = args["endpoint"].as_str().map(str::trim).filter(|s| !s.is_empty());
    if let Some(ep) = endpoint {
        if let Err(e) = vision_ocr::validate_omniparser_endpoint(ep) {
            return mcp_err(e);
        }
    }

    let max_size = args["max_size"].as_u64().map(|v| {
        let clamped = v.min(u64::from(u32::MAX)) as u32;
        (clamped, clamped)
    });
    let req = CaptureRequest {
        monitor_id: args["monitor_id"].as_str().map(String::from),
        max_size,
    };
    let obs = match backend.observe(req).await {
        Ok(o) => o,
        Err(e) => return mcp_err(e.to_string()),
    };
    apply_observation_state(&obs, backend, state);

    let mut png_bytes = Vec::new();
    let enc = PngEncoder::new(&mut png_bytes);
    if let Err(e) = enc.write_image(
        obs.frame.as_raw(),
        obs.frame.width(),
        obs.frame.height(),
        ExtendedColorType::Rgba8,
    ) {
        return mcp_err(format!("failed to encode screenshot PNG: {e}"));
    }

    if let Some(ep) = endpoint {
        match vision_ocr::omniparser_detect(ep, &png_bytes).await {
            Ok(elements) => mcp_json_ok(&json!({
                "backend": "omniparser",
                "endpoint": ep,
                "image_width": obs.frame.width(),
                "image_height": obs.frame.height(),
                "elements": elements,
            })),
            Err(e) => mcp_err(e),
        }
    } else {
        match vision_ocr::ocr_image_bytes(&png_bytes) {
            Ok(ocr) => match serde_json::to_value(&ocr) {
                Ok(v) => mcp_json_ok(&v),
                Err(e) => mcp_err(e.to_string()),
            },
            Err(e) => mcp_err(e),
        }
    }
}

#[cfg(not(target_os = "windows"))]
async fn handle_desktop_ocr(
    _backend: &dyn DesktopBackend,
    _state: &mut SessionGeometry,
    _args: &Value,
) -> Value {
    mcp_err("desktop_ocr is only supported on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::desktop::FakeDesktop;
    use futures::StreamExt;
    use tokio_tungstenite::connect_async;

    #[test]
    fn resolve_agent_identity_prefers_args_then_session_then_env_then_fallback() {
        assert_eq!(
            resolve_agent_identity(Some("  Claude Code \n\t"), Some("Gemini CLI"), Some("Codex")),
            "Claude Code"
        );
        assert_eq!(
            resolve_agent_identity(Some("  \x07\n "), Some("Gemini CLI"), Some("Codex")),
            "Gemini CLI"
        );
        assert_eq!(
            resolve_agent_identity(None, None, Some("OpenAI Codex")),
            "OpenAI Codex"
        );
        assert_eq!(resolve_agent_identity(None, Some(""), None), "MCP Agent");

        let long_name = "A".repeat(60);
        let resolved = resolve_agent_identity(Some(&long_name), None, None);
        assert_eq!(resolved.chars().count(), 40);
    }

    #[test]
    fn build_agent_state_infers_provider_and_enforces_invariants() {
        let claude = build_agent_state("active", "Claude Code", None, "Moving mouse", "MCP", true);
        assert_eq!(claude["provider"], "claude");
        assert_eq!(claude["status"], "active");
        assert_eq!(claude["moving"], true);

        let anthropic = build_agent_state("active", "Anthropic Agent", None, "Clicking", "MCP", true);
        assert_eq!(anthropic["provider"], "claude");

        let openai = build_agent_state("active", "OpenAI Codex", None, "Moving mouse", "MCP", true);
        assert_eq!(openai["provider"], "openai");

        let gpt = build_agent_state("active", "ChatGPT-5", None, "Moving mouse", "MCP", true);
        assert_eq!(gpt["provider"], "openai");

        let gemini = build_agent_state("active", "Gemini CLI", None, "Moving mouse", "MCP", true);
        assert_eq!(gemini["provider"], "gemini");

        let overridden = build_agent_state(
            "active",
            "Custom Agent",
            Some("claude"),
            "Moving mouse",
            "MCP",
            true,
        );
        assert_eq!(overridden["provider"], "claude");

        let standby = standby_agent_state();
        assert_eq!(standby["status"], "ready");
        assert_eq!(standby["agentName"], "GitDive");
        assert_eq!(standby["version"], "GitDive");
        assert_eq!(standby["thinkingLevel"], "");
        assert_eq!(standby["moving"], false);
    }

    #[tokio::test]
    async fn bridge_tcp_ingest_relays_to_ws_and_replays_latest_on_reconnect() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ingest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ingest_addr = ingest_listener.local_addr().unwrap();

        let (tx, _rx) = broadcast::channel::<String>(32);
        let bridge_handle = tokio::spawn(start_ws_bridge_listeners(
            ws_listener,
            ingest_listener,
            tx,
            Duration::from_secs(10),
        ));

        let (mut ws1, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();

        let mut tcp = TcpStream::connect(ingest_addr).await.unwrap();
        tcp.write_all(b"not-valid-json\n").await.unwrap();
        let payload = build_agent_state("active", "Claude Code", None, "Moving mouse", "MCP", true);
        let line = format!("{payload}\n");
        tcp.write_all(line.as_bytes()).await.unwrap();
        tcp.flush().await.unwrap();

        let msg1 = tokio::time::timeout(Duration::from_secs(2), ws1.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let parsed1: Value = serde_json::from_str(msg1.to_text().unwrap()).unwrap();
        assert_eq!(parsed1["agentName"], "Claude Code");
        assert_eq!(parsed1["status"], "active");

        // Second WS client connects AFTER the TCP ingest and must immediately receive replayed latest_state
        let (mut ws2, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();
        let msg2 = tokio::time::timeout(Duration::from_secs(2), ws2.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let parsed2: Value = serde_json::from_str(msg2.to_text().unwrap()).unwrap();
        assert_eq!(parsed2["agentName"], "Claude Code");
        assert_eq!(parsed2["status"], "active");

        bridge_handle.abort();
    }

    #[tokio::test]
    async fn bridge_staleness_ttl_reverts_stuck_active_state_to_standby() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ingest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ingest_addr = ingest_listener.local_addr().unwrap();

        let (tx, _rx) = broadcast::channel::<String>(32);
        let bridge_handle = tokio::spawn(start_ws_bridge_listeners(
            ws_listener,
            ingest_listener,
            tx,
            Duration::from_millis(120),
        ));

        let (mut ws, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();
        let mut tcp = TcpStream::connect(ingest_addr).await.unwrap();
        let payload = build_agent_state("active", "Crashed Agent", None, "Moving mouse", "MCP", true);
        tcp.write_all(format!("{payload}\n").as_bytes()).await.unwrap();
        tcp.flush().await.unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v1: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(v1["status"], "active");

        let second = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v2: Value = serde_json::from_str(second.to_text().unwrap()).unwrap();
        assert_eq!(v2["status"], "ready");
        assert_eq!(v2["agentName"], "GitDive");
        assert_eq!(v2["moving"], false);

        bridge_handle.abort();
    }

    #[tokio::test]
    async fn serve_mcp_with_end_to_end_identity_mapping_stale_retry_and_cooldown() {
        // 1. Start ephemeral bridge
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ingest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ingest_addr = ingest_listener.local_addr().unwrap();
        let (tx, _rx) = broadcast::channel::<String>(32);
        let bridge_handle = tokio::spawn(start_ws_bridge_listeners(
            ws_listener,
            ingest_listener,
            tx,
            Duration::from_secs(10),
        ));
        let (mut ws, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();

        // 2. Start ephemeral mock agent_api HTTP server + temp agent.json
        let agent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_addr = agent_listener.local_addr().unwrap();
        let agent_dir = std::env::temp_dir().join(format!("gitdive_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        let agent_cfg = agent_dir.join("agent.json");
        std::fs::write(
            &agent_cfg,
            json!({ "port": agent_addr.port(), "token": "test-secret" }).to_string(),
        )
        .unwrap();
        let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let agent_handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = agent_listener.accept().await {
                let agent_tx = agent_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let _ = agent_tx.send(req);
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        // 3. Bind ephemeral UDP socket for cursor fallback
        let udp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp_sock.local_addr().unwrap();

        // 4. Multi-monitor FakeDesktop
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![
                MonitorInfo {
                    id: "m1".into(),
                    bounds: Rect { x: 0, y: 0, width: 1000, height: 1000 },
                    scale_factor: 1.0,
                    primary: true,
                },
                MonitorInfo {
                    id: "m2".into(),
                    bounds: Rect { x: 1000, y: 0, width: 1000, height: 1000 },
                    scale_factor: 1.0,
                    primary: false,
                },
            ])
            .unwrap(),
        );

        let (client_in, server_in) = io::duplex(8192);
        let (server_out, client_out) = io::duplex(8192);

        let targets = McpTargets {
            bridge_addr: Some(ingest_addr.to_string()),
            agent_config_path: Some(agent_cfg.clone()),
            cursor_udp_addr: Some(udp_addr.to_string()),
            enable_os_cursor: false,
            cooldown_duration: Duration::from_millis(160),
            cursor_restore_duration: Duration::from_millis(200),
        };

        let backend_dyn: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(serve_mcp_with(backend_dyn, server_in, server_out, targets));

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();

        // initialize with clientInfo.name = "Claude Code"
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "clientInfo": { "name": "Claude Code", "version": "1.0" } }
        });
        writer
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let init_resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "gitdive");

        // desktop_act move on primary monitor
        let move_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "move", "monitor": "m1", "x": 0.5, "y": 0.5 }
            }
        });
        writer
            .write_all(format!("{move_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let move_resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(move_resp["result"]["isError"], json!(true));

        // Verify WS active notification with Claude Code identity
        let ws_active = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ws_active_json: Value = serde_json::from_str(ws_active.to_text().unwrap()).unwrap();
        assert_eq!(ws_active_json["status"], "active");
        assert_eq!(ws_active_json["agentName"], "Claude Code");
        assert_eq!(ws_active_json["provider"], "claude");
        assert_eq!(ws_active_json["moving"], true);

        // Verify Agent POST /activity
        let agent_req = tokio::time::timeout(Duration::from_secs(2), agent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(agent_req.contains("POST /activity HTTP/1.1"));
        assert!(agent_req.contains("Authorization: Bearer test-secret"));
        assert!(agent_req.contains("\"name\":\"Claude Code\""));
        assert!(agent_req.contains("\"state\":\"tool\""));

        // Verify UDP move packet arrived when os cursor was disabled
        let mut udp_buf = [0u8; 128];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), udp_sock.recv_from(&mut udp_buf))
            .await
            .unwrap()
            .unwrap();
        let udp_msg = std::str::from_utf8(&udp_buf[..n]).unwrap();
        assert!(udp_msg.starts_with("move:"));

        // Wait for cooldown -> standby WS + Agent done + UDP hide (drain intermediate phase updates)
        let ws_ready_json = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = ws.next().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                if v["status"] == "ready" {
                    break v;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ws_ready_json["status"], "ready");
        assert_eq!(ws_ready_json["agentName"], "GitDive");
        assert_eq!(ws_ready_json["moving"], false);

        // Verify drag and scroll apply monitor mapping on m2 (x in [0.5, 1.0] of virtual desktop)
        let drag_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "drag", "monitor": "m2", "x": 0.2, "y": 0.2, "to_x": 0.8, "to_y": 0.8 }
            }
        });
        writer
            .write_all(format!("{drag_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let drag_resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(drag_resp["result"]["isError"], json!(true));

        let scroll_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "scroll", "monitor": "m2", "x": 0.4, "y": 0.6, "delta": -1 }
            }
        });
        writer
            .write_all(format!("{scroll_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let scroll_resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(scroll_resp["result"]["isError"], json!(true));

        let v_bounds = Rect {
            x: 0,
            y: 0,
            width: 2000,
            height: 1000,
        };
        let recorded = desktop.recorded();
        let has_mapped_drag = recorded.iter().any(|p| match p {
            Primitive::Drag { from, to, .. } => {
                from.to_pixel(v_bounds).ok() == Some((1200, 200))
                    && to.to_pixel(v_bounds).ok() == Some((1799, 799))
            }
            _ => false,
        });
        assert!(has_mapped_drag, "drag endpoints must be mapped into m2 [1000..1999], recorded={recorded:?}");
        let has_mapped_scroll = recorded.iter().any(|p| match p {
            Primitive::Scroll { target, .. } => {
                target.to_pixel(v_bounds).ok() == Some((1400, 599))
            }
            _ => false,
        });
        assert!(has_mapped_scroll, "scroll target must be mapped into m2 [1000..1999], recorded={recorded:?}");

        // Force StaleObservation by changing monitor geometry and verify retry succeeds
        desktop
            .set_monitors(vec![MonitorInfo {
                id: "m1".into(),
                bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
                scale_factor: 1.0,
                primary: true,
            }])
            .unwrap();

        let retry_req = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "move", "x": 0.25, "y": 0.25, "agent_name": "Codex" }
            }
        });
        writer
            .write_all(format!("{retry_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let retry_resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(
            retry_resp["result"]["isError"],
            json!(true),
            "StaleObservation should be retried after re-observing: {retry_resp}"
        );

        // Close stdin -> EOF cleanup
        drop(writer);
        mcp_handle.await.unwrap().unwrap();
        bridge_handle.abort();
        agent_handle.abort();
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    #[tokio::test]
    async fn serve_mcp_with_emits_standby_immediately_on_action_error() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ingest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ingest_addr = ingest_listener.local_addr().unwrap();
        let (tx, _rx) = broadcast::channel::<String>(32);
        let bridge_handle = tokio::spawn(start_ws_bridge_listeners(
            ws_listener,
            ingest_listener,
            tx,
            Duration::from_secs(10),
        ));
        let (mut ws, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();

        let desktop = Arc::new(FakeDesktop::new());
        let (client_in, server_in) = io::duplex(4096);
        let (server_out, client_out) = io::duplex(4096);

        let targets = McpTargets {
            bridge_addr: Some(ingest_addr.to_string()),
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let mcp_handle = tokio::spawn(serve_mcp_with(desktop, server_in, server_out, targets));

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();

        // Out-of-range coordinate triggers DesktopError::InvalidInput
        let bad_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "move", "x": 2.5, "y": 0.5, "agent_name": "Gemini CLI" }
            }
        });
        writer
            .write_all(format!("{bad_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let resp: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["result"]["isError"], json!(true));

        let ws1 = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v1: Value = serde_json::from_str(ws1.to_text().unwrap()).unwrap();
        assert_eq!(v1["status"], "active");

        let v2 = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = ws.next().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                if v["status"] == "ready" {
                    break v;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(v2["status"], "ready");
        assert_eq!(v2["moving"], false);

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
        bridge_handle.abort();
    }

    #[tokio::test]
    async fn drag_and_scroll_with_omitted_coords_and_monitor_do_not_double_map_cur_xy() {
        let monitors_norm = vec![
            ("m1".to_string(), 0.0, 0.0, 0.5, 1.0),
            ("m2".to_string(), 0.5, 0.0, 0.5, 1.0),
        ];
        // Direct check on target_norm_for_action when cur_x/cur_y are already in m2 virtual-desktop coords (0.75, 0.5)
        let scroll_args = json!({ "action": "scroll", "monitor": "m2", "delta": -1 });
        let scroll_target = target_norm_for_action("scroll", &scroll_args, &monitors_norm, 0.75, 0.5).unwrap();
        assert!((scroll_target.0 - 0.75).abs() < 1e-9, "got {}", scroll_target.0);
        assert!((scroll_target.1 - 0.5).abs() < 1e-9, "got {}", scroll_target.1);

        let drag_omitted_to = json!({ "action": "drag", "monitor": "m2", "x": 0.2, "y": 0.4 });
        let drag_target = target_norm_for_action("drag", &drag_omitted_to, &monitors_norm, 0.75, 0.5).unwrap();
        assert!((drag_target.0 - 0.6).abs() < 1e-9, "got {}", drag_target.0);
        assert!((drag_target.1 - 0.4).abs() < 1e-9, "got {}", drag_target.1);

        // End-to-end check via serve_mcp_with on multi-monitor FakeDesktop
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![
                MonitorInfo {
                    id: "m1".into(),
                    bounds: Rect { x: 0, y: 0, width: 1000, height: 1000 },
                    scale_factor: 1.0,
                    primary: true,
                },
                MonitorInfo {
                    id: "m2".into(),
                    bounds: Rect { x: 1000, y: 0, width: 1000, height: 1000 },
                    scale_factor: 1.0,
                    primary: false,
                },
            ])
            .unwrap(),
        );

        let (client_in, server_in) = io::duplex(8192);
        let (server_out, client_out) = io::duplex(8192);
        let targets = McpTargets {
            bridge_addr: None,
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let mcp_handle = tokio::spawn(serve_mcp_with(desktop.clone(), server_in, server_out, targets));
        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();

        // 1. Move to center of m2 -> cur_x becomes 0.75, cur_y becomes 0.5
        let move_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "move", "monitor": "m2", "x": 0.5, "y": 0.5 }
            }
        });
        writer.write_all(format!("{move_req}\n").as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let _ = reader.next_line().await.unwrap().unwrap();

        // 2. Scroll with monitor="m2" and omitted x/y -> must stay at (0.75, 0.5)
        let scroll_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "scroll", "monitor": "m2", "delta": -1 }
            }
        });
        writer.write_all(format!("{scroll_req}\n").as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let scroll_resp: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(scroll_resp["result"]["isError"], json!(true));

        // 3. Drag with monitor="m2", omitted x/y, explicit to_x=0.8, to_y=0.6 -> from=(0.75, 0.5), to=(0.9, 0.6)
        let drag_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "drag", "monitor": "m2", "to_x": 0.8, "to_y": 0.6 }
            }
        });
        writer.write_all(format!("{drag_req}\n").as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let drag_resp: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(drag_resp["result"]["isError"], json!(true));

        // 4. Drag with monitor="m2", explicit x=0.2, y=0.4, omitted to_x/to_y -> from=(0.6, 0.4), to=(0.6, 0.4)
        let drag_omit_to_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "drag", "monitor": "m2", "x": 0.2, "y": 0.4 }
            }
        });
        writer.write_all(format!("{drag_omit_to_req}\n").as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let drag_omit_to_resp: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_ne!(drag_omit_to_resp["result"]["isError"], json!(true));

        let v_bounds = Rect {
            x: 0,
            y: 0,
            width: 2000,
            height: 1000,
        };
        let recorded = desktop.recorded();
        let scroll_ok = recorded.iter().any(|p| match p {
            Primitive::Scroll { target, .. } => {
                target.to_pixel(v_bounds).ok() == Some((1500, 500))
            }
            _ => false,
        });
        assert!(scroll_ok, "scroll with omitted x/y must preserve cur=(1500, 500) without double mapping: {recorded:?}");

        let drag_from_cur_ok = recorded.iter().any(|p| match p {
            Primitive::Drag { from, to, .. } => {
                from.to_pixel(v_bounds).ok() == Some((1500, 500))
                    && to.to_pixel(v_bounds).ok() == Some((1799, 599))
            }
            _ => false,
        });
        assert!(drag_from_cur_ok, "drag with omitted x/y must start at cur=(1500, 500) without double mapping: {recorded:?}");

        let drag_omit_to_ok = recorded.iter().any(|p| match p {
            Primitive::Drag { from, to, .. } => {
                from.to_pixel(v_bounds).ok() == Some((1200, 400))
                    && to.to_pixel(v_bounds).ok() == Some((1200, 400))
            }
            _ => false,
        });
        assert!(drag_omit_to_ok, "drag with omitted to_x/to_y must keep mapped from=(1200, 400) without double mapping: {recorded:?}");

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn closed_loop_corrects_injected_drift_and_verifies_within_2px() {
        let desktop = Arc::new(FakeDesktop::new());
        // Inject +15px horizontal drift on the first 2 moves; closed-loop controller must correct it.
        desktop.set_move_drift(15, 0, 2);

        let (mut writer, reader) = tokio::io::duplex(16384);
        let (out_writer, out_reader) = tokio::io::duplex(16384);
        let targets = McpTargets {
            bridge_addr: None,
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(async move {
            serve_mcp_with(backend, reader, out_writer, targets).await
        });
        let mut resp_lines = BufReader::new(out_reader).lines();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "move", "x": 0.5, "y": 0.5 }
            }
        });
        desktop.inject_physical(desktop::InputKind::Motion { dx: 12.0, dy: 0.0 });
        writer.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let resp: Value = serde_json::from_str(&resp_lines.next_line().await.unwrap().unwrap()).unwrap();
        let report: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();

        assert_eq!(report["status"].as_str(), Some("ok"), "drift should be corrected: {report}");
        assert!(
            report["actual"]["error_px"].as_f64().unwrap_or(99.0) <= 2.0,
            "final error_px must be <= 2.0: {report}"
        );
        let has_correction = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "drift_correct" || e["kind"] == "verify_retry");
        assert!(has_correction, "expected drift_correct or verify_retry event: {report}");

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn closed_loop_aborts_on_physical_human_input_without_clicking() {
        let desktop = Arc::new(FakeDesktop::new());

        // Bind a mock Agent HTTP server as a deterministic rendezvous after
        // `execute_closed_loop_action` records `started` and begins the move phase.
        let agent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_addr = agent_listener.local_addr().unwrap();
        let agent_dir =
            std::env::temp_dir().join(format!("gitdive_abort_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        let agent_cfg = agent_dir.join("agent.json");
        std::fs::write(
            &agent_cfg,
            json!({ "port": agent_addr.port(), "token": "abort-secret" }).to_string(),
        )
        .unwrap();

        let desktop_phys = desktop.clone();
        let agent_handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = agent_listener.accept().await {
                let desktop_phys = desktop_phys.clone();
                tokio::spawn(async move {
                    let mut req_buf = Vec::with_capacity(512);
                    let mut chunk = [0u8; 512];
                    loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        let s = String::from_utf8_lossy(&req_buf);
                        if s.contains("\r\n\r\n") && s.contains('}') {
                            if s.contains("\"detail\":\"Moving\"") {
                                desktop_phys.inject_physical(desktop::InputKind::Motion {
                                    dx: 12.0,
                                    dy: 0.0,
                                });
                            }
                            break;
                        }
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.flush().await;
                });
            }
        });

        let (mut writer, reader) = tokio::io::duplex(16384);
        let (out_writer, out_reader) = tokio::io::duplex(16384);
        let targets = McpTargets {
            bridge_addr: None,
            agent_config_path: Some(agent_cfg.clone()),
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(async move {
            serve_mcp_with(backend, reader, out_writer, targets).await
        });
        let mut resp_lines = BufReader::new(out_reader).lines();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": { "action": "click", "x": 0.8, "y": 0.8 }
            }
        });
        writer
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let resp: Value =
            serde_json::from_str(&resp_lines.next_line().await.unwrap().unwrap()).unwrap();
        let report: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();

        assert_eq!(
            report["status"].as_str(),
            Some("aborted_human"),
            "expected aborted_human: {report}"
        );
        let clicked = desktop
            .recorded()
            .iter()
            .any(|p| matches!(p, Primitive::Click { .. }));
        assert!(!clicked, "must NOT click after human override");

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
        agent_handle.abort();
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    #[tokio::test]
    async fn closed_loop_expect_mismatch_aborts_click() {
        let desktop = Arc::new(FakeDesktop::new());
        desktop.set_uia_elements(vec![UiaElementInfo {
            name: "Cancel".into(),
            control_type: "Button".into(),
            automation_id: "btnCancel".into(),
            rect: [600, 320, 680, 400],
            center: [640, 360],
            is_enabled: true,
            has_keyboard_focus: false,
            monitor: Some("primary".into()),
        }]);

        let (mut writer, reader) = tokio::io::duplex(16384);
        let (out_writer, out_reader) = tokio::io::duplex(16384);
        let targets = McpTargets {
            bridge_addr: None,
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(async move {
            serve_mcp_with(backend, reader, out_writer, targets).await
        });
        let mut resp_lines = BufReader::new(out_reader).lines();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": {
                    "action": "click",
                    "x": 0.5,
                    "y": 0.5,
                    "expect": { "name": "Start", "control_type": "Button" }
                }
            }
        });
        desktop.inject_physical(desktop::InputKind::Motion { dx: 12.0, dy: 0.0 });
        writer.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let resp: Value = serde_json::from_str(&resp_lines.next_line().await.unwrap().unwrap()).unwrap();
        let report: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();

        assert_eq!(report["status"].as_str(), Some("mismatch"), "expected mismatch: {report}");
        assert_eq!(report["under_pointer"]["name"].as_str(), Some("Cancel"));
        let clicked = desktop.recorded().iter().any(|p| matches!(p, Primitive::Click { .. }));
        assert!(!clicked, "must NOT click on expect mismatch");

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn desktop_locate_and_desktop_events_return_ordered_data() {
        let desktop = Arc::new(FakeDesktop::new());
        desktop.set_uia_elements(vec![UiaElementInfo {
            name: "Start".into(),
            control_type: "Button".into(),
            automation_id: "StartButton".into(),
            rect: [468, 680, 516, 720],
            center: [492, 700],
            is_enabled: true,
            has_keyboard_focus: false,
            monitor: Some("primary".into()),
        }]);
        desktop.set_active_window(Some(desktop::WindowInfo {
            id: "0x1".into(),
            title: "Paint".into(),
            app: Some("MSPaintApp".into()),
            bounds: None,
        }));
        desktop.set_cursor_shape(desktop::CursorShape::Cross);
        desktop.inject_physical(desktop::InputKind::Motion { dx: 5.0, dy: 0.0 });

        let (mut writer, reader) = tokio::io::duplex(16384);
        let (out_writer, out_reader) = tokio::io::duplex(16384);
        let targets = McpTargets {
            bridge_addr: None,
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        };
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(async move {
            serve_mcp_with(backend, reader, out_writer, targets).await
        });
        let mut resp_lines = BufReader::new(out_reader).lines();

        // 1. Test desktop_locate
        let locate_req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "desktop_locate",
                "arguments": { "name": "Start", "control_type": "Button", "scope": "taskbar" }
            }
        });
        writer.write_all(format!("{locate_req}\n").as_bytes()).await.unwrap();
        let locate_resp: Value = serde_json::from_str(&resp_lines.next_line().await.unwrap().unwrap()).unwrap();
        let locate_body: Value = serde_json::from_str(locate_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(locate_body["count"].as_u64(), Some(1));
        assert_eq!(locate_body["elements"][0]["name"].as_str(), Some("Start"));

        // 2. Test desktop_events ordering
        let events_req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "desktop_events",
                "arguments": { "since_seq": 0 }
            }
        });
        writer.write_all(format!("{events_req}\n").as_bytes()).await.unwrap();
        let events_resp: Value = serde_json::from_str(&resp_lines.next_line().await.unwrap().unwrap()).unwrap();
        let events_body: Value = serde_json::from_str(events_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let evts = events_body["events"].as_array().unwrap();
        assert_eq!(evts.len(), 3, "expected 3 ordered events: {events_body}");
        assert_eq!(evts[0]["seq"].as_u64(), Some(1));
        assert_eq!(evts[1]["seq"].as_u64(), Some(2));
        assert_eq!(evts[2]["seq"].as_u64(), Some(3));
        assert_eq!(evts[0]["kind"].as_str(), Some("foreground_changed"));
        assert_eq!(evts[1]["kind"].as_str(), Some("cursor_shape_changed"));
        assert_eq!(evts[2]["kind"].as_str(), Some("human_input"));

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    fn mixed_dpi_l_shaped_monitors() -> Vec<MonitorInfo> {
        vec![
            MonitorInfo {
                id: "\\\\.\\DISPLAY1".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.25,
                primary: true,
            },
            MonitorInfo {
                id: "\\\\.\\DISPLAY2".into(),
                bounds: Rect {
                    x: 1080,
                    y: -2160,
                    width: 4096,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: false,
            },
        ]
    }

    fn mixed_dpi_l_shaped_desktop() -> Arc<FakeDesktop> {
        Arc::new(FakeDesktop::with_monitors(mixed_dpi_l_shaped_monitors()).unwrap())
    }

    fn test_mcp_targets() -> McpTargets {
        McpTargets {
            bridge_addr: None,
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_secs(10),
            cursor_restore_duration: Duration::from_secs(10),
        }
    }

    async fn call_mcp_tool(
        writer: &mut io::DuplexStream,
        lines: &mut io::Lines<BufReader<io::DuplexStream>>,
        id: u64,
        tool_name: &str,
        arguments: Value,
    ) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        writer
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
    }

    struct ScopeSpyBackend {
        inner: Arc<FakeDesktop>,
        locate_calls: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl ScopeSpyBackend {
        fn new(inner: Arc<FakeDesktop>) -> Self {
            Self {
                inner,
                locate_calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Option<String>)> {
            self.locate_calls.lock().unwrap().clone()
        }
    }

    impl DesktopBackend for ScopeSpyBackend {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> futures::future::BoxFuture<'_, Result<Observation, DesktopError>> {
            self.inner.observe(request)
        }

        fn apply(
            &self,
            observation_id: u64,
            primitive: Primitive,
            cancellation_token: CancellationToken,
        ) -> futures::future::BoxFuture<'_, Result<desktop::Receipt, DesktopError>> {
            self.inner.apply(observation_id, primitive, cancellation_token)
        }

        fn events(
            &self,
        ) -> futures::stream::BoxStream<'static, Result<desktop::InputEvent, DesktopError>> {
            self.inner.events()
        }

        fn release_all_inputs(&self) -> futures::future::BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.release_all_inputs()
        }

        fn capabilities(&self) -> desktop::Capabilities {
            self.inner.capabilities()
        }

        fn capture_backend(&self) -> Option<&'static str> {
            self.inner.capture_backend()
        }

        fn sensor_snapshot(&self) -> Option<desktop::PointerSample> {
            self.inner.sensor_snapshot()
        }

        fn physical_input_since(&self, since: tokio::time::Instant) -> bool {
            self.inner.physical_input_since(since)
        }

        fn sensor_events_since(&self, since_seq: u64) -> (Vec<desktop::SensorEvent>, u64) {
            self.inner.sensor_events_since(since_seq)
        }

        fn uia_element_at(&self, x: i32, y: i32) -> Option<UiaElementInfo> {
            self.inner.uia_element_at(x, y)
        }

        fn uia_locate(
            &self,
            name: Option<&str>,
            control_type: Option<&str>,
            automation_id: Option<&str>,
            scope: &str,
            max_results: usize,
        ) -> Vec<UiaElementInfo> {
            self.inner
                .uia_locate(name, control_type, automation_id, scope, max_results)
        }

        fn uia_locate_in_monitor(
            &self,
            name: Option<&str>,
            control_type: Option<&str>,
            automation_id: Option<&str>,
            scope: &str,
            monitor: Option<&str>,
            max_results: usize,
        ) -> Vec<UiaElementInfo> {
            self.locate_calls
                .lock()
                .unwrap()
                .push((scope.to_string(), monitor.map(String::from)));
            self.inner.uia_locate_in_monitor(
                name,
                control_type,
                automation_id,
                scope,
                monitor,
                max_results,
            )
        }

        fn capture_region_hash(&self, center: (i32, i32), radius: u32) -> Option<u64> {
            self.inner.capture_region_hash(center, radius)
        }
    }

    #[tokio::test]
    async fn mixed_dpi_observe_single_monitor_preserves_virtual_geometry_and_allows_cross_monitor_acts() {
        let desktop = mixed_dpi_l_shaped_desktop();
        let (mut writer, reader) = io::duplex(65536);
        let (out_writer, out_reader) = io::duplex(65536);
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle =
            tokio::spawn(serve_mcp_with(backend, reader, out_writer, test_mcp_targets()));
        let mut lines = BufReader::new(out_reader).lines();

        // Position pointer on DISPLAY1 (960, 540) first so single-monitor observe has an in-bounds pointer.
        let init_move = call_mcp_tool(
            &mut writer,
            &mut lines,
            1,
            "desktop_act",
            json!({ "action": "move", "monitor": "\\\\.\\DISPLAY1", "x": 0.5, "y": 0.5 }),
        )
        .await;
        assert_ne!(init_move["result"]["isError"], json!(true));

        // 1. Observe DISPLAY1 only -> must preserve full virtual_bounds, norm_bounds, virtual pointer, capture_bounds, image_size.
        let obs1 = call_mcp_tool(
            &mut writer,
            &mut lines,
            2,
            "desktop_observe",
            json!({ "monitor_id": "\\\\.\\DISPLAY1" }),
        )
        .await;
        assert_ne!(obs1["result"]["isError"], json!(true), "{obs1}");
        let meta1: Value =
            serde_json::from_str(obs1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            meta1["virtual_bounds"],
            json!({ "x": 0, "y": -2160, "width": 5176, "height": 3240 })
        );
        assert_eq!(
            meta1["capture_bounds"],
            json!({ "x": 0, "y": 0, "width": 1920, "height": 1080 })
        );
        assert_eq!(meta1["image_size"], json!({ "width": 1920, "height": 1080 }));

        let png1 = STANDARD
            .decode(obs1["result"]["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let img1 = image::load_from_memory(&png1).unwrap();
        assert_eq!((img1.width(), img1.height()), (1920, 1080));

        let mons = meta1["monitors"].as_array().unwrap();
        assert_eq!(mons.len(), 2);
        let d1 = mons.iter().find(|m| m["id"] == "\\\\.\\DISPLAY1").unwrap();
        let d2 = mons.iter().find(|m| m["id"] == "\\\\.\\DISPLAY2").unwrap();
        assert!((d1["norm_bounds"]["x"].as_f64().unwrap() - 0.0).abs() < 1e-9);
        assert!((d1["norm_bounds"]["y"].as_f64().unwrap() - 2160.0 / 3240.0).abs() < 1e-9);
        assert!((d1["norm_bounds"]["width"].as_f64().unwrap() - 1920.0 / 5176.0).abs() < 1e-9);
        assert!((d1["norm_bounds"]["height"].as_f64().unwrap() - 1080.0 / 3240.0).abs() < 1e-9);
        assert!((d2["norm_bounds"]["x"].as_f64().unwrap() - 1080.0 / 5176.0).abs() < 1e-9);
        assert!((d2["norm_bounds"]["y"].as_f64().unwrap() - 0.0).abs() < 1e-9);
        assert!((d2["norm_bounds"]["width"].as_f64().unwrap() - 4096.0 / 5176.0).abs() < 1e-9);
        assert!((d2["norm_bounds"]["height"].as_f64().unwrap() - 2160.0 / 3240.0).abs() < 1e-9);

        assert_eq!(meta1["pointer"]["phys"], json!([960, 540]));
        assert_eq!(meta1["pointer"]["monitor"], json!("\\\\.\\DISPLAY1"));
        assert!((meta1["pointer"]["x"].as_f64().unwrap() - 960.0 / 5175.0).abs() < 1e-6);
        assert!((meta1["pointer"]["y"].as_f64().unwrap() - 2700.0 / 3239.0).abs() < 1e-6);

        // 2. Subsequent move & click on DISPLAY2 (0.5, 0.5) must succeed and target (3128, -1080).
        let move2 = call_mcp_tool(
            &mut writer,
            &mut lines,
            3,
            "desktop_act",
            json!({ "action": "move", "monitor": "\\\\.\\DISPLAY2", "x": 0.5, "y": 0.5 }),
        )
        .await;
        assert_ne!(move2["result"]["isError"], json!(true), "{move2}");
        let move2_rep: Value =
            serde_json::from_str(move2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(move2_rep["status"], "ok");
        assert_eq!(move2_rep["requested"]["phys"], json!([3128, -1080]));
        assert_eq!(move2_rep["actual"]["phys"], json!([3128, -1080]));
        assert_eq!(move2_rep["actual"]["monitor"], json!("\\\\.\\DISPLAY2"));

        // Observe DISPLAY1 while pointer is on DISPLAY2 -> meta.pointer still reports virtual-desktop (3128, -1080).
        let obs2 = call_mcp_tool(
            &mut writer,
            &mut lines,
            4,
            "desktop_observe",
            json!({ "monitor_id": "\\\\.\\DISPLAY1" }),
        )
        .await;
        let meta2: Value =
            serde_json::from_str(obs2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta2["pointer"]["phys"], json!([3128, -1080]));
        assert_eq!(meta2["pointer"]["monitor"], json!("\\\\.\\DISPLAY2"));
        assert!((meta2["pointer"]["x"].as_f64().unwrap() - 3128.0 / 5175.0).abs() < 1e-6);
        assert!((meta2["pointer"]["y"].as_f64().unwrap() - 1080.0 / 3239.0).abs() < 1e-6);

        let click2 = call_mcp_tool(
            &mut writer,
            &mut lines,
            5,
            "desktop_act",
            json!({ "action": "click", "monitor": "\\\\.\\DISPLAY2", "x": 0.5, "y": 0.5 }),
        )
        .await;
        assert_ne!(click2["result"]["isError"], json!(true), "{click2}");
        let click2_rep: Value =
            serde_json::from_str(click2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(click2_rep["status"], "ok");
        assert_eq!(click2_rep["requested"]["phys"], json!([3128, -1080]));
        assert_eq!(click2_rep["actual"]["phys"], json!([3128, -1080]));

        // 3. Re-observe DISPLAY1, then drag & scroll on DISPLAY2 without InvalidInput.
        let _ = call_mcp_tool(
            &mut writer,
            &mut lines,
            6,
            "desktop_observe",
            json!({ "monitor_id": "\\\\.\\DISPLAY1" }),
        )
        .await;
        let drag2 = call_mcp_tool(
            &mut writer,
            &mut lines,
            7,
            "desktop_act",
            json!({
                "action": "drag",
                "monitor": "\\\\.\\DISPLAY2",
                "x": 0.5,
                "y": 0.5,
                "to_x": 0.6,
                "to_y": 0.6
            }),
        )
        .await;
        assert_ne!(drag2["result"]["isError"], json!(true), "{drag2}");
        let drag2_rep: Value =
            serde_json::from_str(drag2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(drag2_rep["status"], "ok");
        assert_eq!(drag2_rep["actual"]["monitor"], json!("\\\\.\\DISPLAY2"));

        let _ = call_mcp_tool(
            &mut writer,
            &mut lines,
            8,
            "desktop_observe",
            json!({ "monitor_id": "\\\\.\\DISPLAY1" }),
        )
        .await;
        let scroll2 = call_mcp_tool(
            &mut writer,
            &mut lines,
            9,
            "desktop_act",
            json!({
                "action": "scroll",
                "monitor": "\\\\.\\DISPLAY2",
                "x": 0.5,
                "y": 0.5,
                "delta": -2
            }),
        )
        .await;
        assert_ne!(scroll2["result"]["isError"], json!(true), "{scroll2}");
        let scroll2_rep: Value =
            serde_json::from_str(scroll2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(scroll2_rep["status"], "ok");
        assert_eq!(scroll2_rep["actual"]["phys"], json!([3128, -1080]));

        let v_bounds = Rect {
            x: 0,
            y: -2160,
            width: 5176,
            height: 3240,
        };
        let recorded = desktop.recorded();
        assert!(
            recorded.iter().any(|p| matches!(
                p,
                Primitive::Click { point, .. } if point.to_pixel(v_bounds).ok() == Some((3128, -1080))
            )),
            "expected click at (3128, -1080): {recorded:?}"
        );
        assert!(
            recorded.iter().any(|p| matches!(
                p,
                Primitive::Drag { from, .. } if from.to_pixel(v_bounds).ok() == Some((3128, -1080))
            )),
            "expected drag from (3128, -1080): {recorded:?}"
        );
        assert!(
            recorded.iter().any(|p| matches!(
                p,
                Primitive::Scroll { target, .. } if target.to_pixel(v_bounds).ok() == Some((3128, -1080))
            )),
            "expected scroll at (3128, -1080): {recorded:?}"
        );

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mixed_dpi_observe_region_with_max_size_crops_in_physical_pixels_then_downscales() {
        let desktop = mixed_dpi_l_shaped_desktop();
        let mut frame = image::RgbaImage::new(5176, 3240);
        // Red patch around DISPLAY2 center (3128, -1080) -> frame (3128, 1080)
        for dy in -20..=20 {
            for dx in -20..=20 {
                frame.put_pixel(
                    (3128 + dx) as u32,
                    (1080 + dy) as u32,
                    image::Rgba([255, 0, 0, 255]),
                );
            }
        }
        // Blue patch around DISPLAY1 center (960, 540) -> frame (960, 2700)
        for dy in -20..=20 {
            for dx in -20..=20 {
                frame.put_pixel(
                    (960 + dx) as u32,
                    (2700 + dy) as u32,
                    image::Rgba([0, 0, 255, 255]),
                );
            }
        }
        desktop.set_frame(frame).unwrap();

        let (mut writer, reader) = io::duplex(65536);
        let (out_writer, out_reader) = io::duplex(65536);
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle =
            tokio::spawn(serve_mcp_with(backend, reader, out_writer, test_mcp_targets()));
        let mut lines = BufReader::new(out_reader).lines();

        // Move pointer to (3128, -1080) on DISPLAY2.
        let mv = call_mcp_tool(
            &mut writer,
            &mut lines,
            1,
            "desktop_act",
            json!({ "action": "move", "monitor": "\\\\.\\DISPLAY2", "x": 0.5, "y": 0.5 }),
        )
        .await;
        assert_ne!(mv["result"]["isError"], json!(true));

        // 1. around_pointer + max_size: crops physical 400x400 around (3128, -1080), then downscales to 100x100.
        let obs_ptr = call_mcp_tool(
            &mut writer,
            &mut lines,
            2,
            "desktop_observe",
            json!({
                "region": { "around_pointer": true, "radius": 200 },
                "max_size": 100
            }),
        )
        .await;
        assert_ne!(obs_ptr["result"]["isError"], json!(true), "{obs_ptr}");
        let meta_ptr: Value =
            serde_json::from_str(obs_ptr["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            meta_ptr["capture_bounds"],
            json!({ "x": 2928, "y": -1280, "width": 400, "height": 400 })
        );
        assert_eq!(meta_ptr["image_size"], json!({ "width": 100, "height": 100 }));
        let png_ptr = STANDARD
            .decode(obs_ptr["result"]["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let img_ptr = image::load_from_memory(&png_ptr).unwrap().to_rgba8();
        assert_eq!(img_ptr.dimensions(), (100, 100));
        let center_px = img_ptr.get_pixel(50, 50);
        assert!(
            center_px[0] > 200 && center_px[2] < 50,
            "expected red patch at cropped center, got {center_px:?}"
        );

        // 2. Explicit region rect on DISPLAY1 + max_size: crops physical 960x540 at (480, 270), then downscales to 240x135.
        let obs_rect = call_mcp_tool(
            &mut writer,
            &mut lines,
            3,
            "desktop_observe",
            json!({
                "monitor_id": "\\\\.\\DISPLAY1",
                "region": { "x": 0.25, "y": 0.25, "width": 0.5, "height": 0.5 },
                "max_size": 240
            }),
        )
        .await;
        assert_ne!(obs_rect["result"]["isError"], json!(true), "{obs_rect}");
        let meta_rect: Value =
            serde_json::from_str(obs_rect["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            meta_rect["capture_bounds"],
            json!({ "x": 480, "y": 270, "width": 960, "height": 540 })
        );
        assert_eq!(meta_rect["image_size"], json!({ "width": 240, "height": 135 }));
        let png_rect = STANDARD
            .decode(obs_rect["result"]["content"][1]["data"].as_str().unwrap())
            .unwrap();
        let img_rect = image::load_from_memory(&png_rect).unwrap().to_rgba8();
        assert_eq!(img_rect.dimensions(), (240, 135));
        let rect_center_px = img_rect.get_pixel(120, 67);
        assert!(
            rect_center_px[2] > 200 && rect_center_px[0] < 50,
            "expected blue patch at explicit region center, got {rect_center_px:?}"
        );

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mixed_dpi_click_display1_normalized_hits_491_1049_within_2px() {
        let desktop = mixed_dpi_l_shaped_desktop();
        let (mut writer, reader) = io::duplex(65536);
        let (out_writer, out_reader) = io::duplex(65536);
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle =
            tokio::spawn(serve_mcp_with(backend, reader, out_writer, test_mcp_targets()));
        let mut lines = BufReader::new(out_reader).lines();

        let resp = call_mcp_tool(
            &mut writer,
            &mut lines,
            1,
            "desktop_act",
            json!({
                "action": "click",
                "monitor": "\\\\.\\DISPLAY1",
                "x": 0.256,
                "y": 0.972
            }),
        )
        .await;
        assert_ne!(resp["result"]["isError"], json!(true), "{resp}");
        let report: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(report["status"], "ok", "{report}");
        assert_eq!(report["requested"]["phys"], json!([491, 1049]));
        assert_eq!(report["actual"]["phys"], json!([491, 1049]));
        assert_eq!(report["actual"]["monitor"], json!("\\\\.\\DISPLAY1"));
        assert!(
            report["actual"]["error_px"].as_f64().unwrap_or(99.0) <= 2.0,
            "{report}"
        );

        let v_bounds = Rect {
            x: 0,
            y: -2160,
            width: 5176,
            height: 3240,
        };
        let clicked_491_1049 = desktop.recorded().iter().any(|p| {
            matches!(
                p,
                Primitive::Click { point, .. } if point.to_pixel(v_bounds).ok() == Some((491, 1049))
            )
        });
        assert!(clicked_491_1049, "expected click at (491, 1049)");

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mixed_dpi_cross_monitor_move_skips_dead_zone_without_drift_correct() {
        let desktop = mixed_dpi_l_shaped_desktop();
        let monitors = mixed_dpi_l_shaped_monitors();
        let v_bounds = Rect {
            x: 0,
            y: -2160,
            width: 5176,
            height: 3240,
        };
        let (mut writer, reader) = io::duplex(65536);
        let (out_writer, out_reader) = io::duplex(65536);
        let backend: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle =
            tokio::spawn(serve_mcp_with(backend, reader, out_writer, test_mcp_targets()));
        let mut lines = BufReader::new(out_reader).lines();

        // Start at DISPLAY1 (100, 500).
        let start_resp = call_mcp_tool(
            &mut writer,
            &mut lines,
            1,
            "desktop_act",
            json!({
                "action": "move",
                "monitor": "\\\\.\\DISPLAY1",
                "x": 100.0 / 1919.0,
                "y": 500.0 / 1079.0
            }),
        )
        .await;
        assert_ne!(start_resp["result"]["isError"], json!(true), "{start_resp}");
        let start_report: Value =
            serde_json::from_str(start_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(start_report["actual"]["phys"], json!([100, 500]));
        let recorded_before = desktop.recorded().len();

        // Move across the L-shaped dead zone to DISPLAY2 (1500, -1500).
        let cross_resp = call_mcp_tool(
            &mut writer,
            &mut lines,
            2,
            "desktop_act",
            json!({
                "action": "move",
                "monitor": "\\\\.\\DISPLAY2",
                "x": (1500.0 - 1080.0) / 4095.0,
                "y": (-1500.0 - (-2160.0)) / 2159.0
            }),
        )
        .await;
        assert_ne!(cross_resp["result"]["isError"], json!(true), "{cross_resp}");
        let cross_report: Value =
            serde_json::from_str(cross_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(cross_report["status"], "ok", "{cross_report}");
        assert_eq!(cross_report["requested"]["phys"], json!([1500, -1500]));
        assert_eq!(cross_report["actual"]["phys"], json!([1500, -1500]));
        assert_eq!(cross_report["actual"]["monitor"], json!("\\\\.\\DISPLAY2"));
        assert!(
            !cross_report["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "drift_correct"),
            "cross-monitor move must not trigger drift_correct: {cross_report}"
        );

        let all_recorded = desktop.recorded();
        let cross_moves: Vec<(i32, i32)> = all_recorded[recorded_before..]
            .iter()
            .filter_map(|p| match p {
                Primitive::Move { point } => point.to_pixel(v_bounds).ok(),
                _ => None,
            })
            .collect();
        assert!(!cross_moves.is_empty());
        assert_eq!(cross_moves.last().copied(), Some((1500, -1500)));
        for (px, py) in &cross_moves {
            assert!(
                !(*px < 1080 && *py < 0),
                "intermediate move point ({px}, {py}) entered L-shaped dead zone"
            );
            assert!(
                monitors.iter().any(|m| m.bounds.contains(*px, *py)),
                "intermediate move point ({px}, {py}) must be inside an active monitor"
            );
        }

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mixed_dpi_locate_omitted_scope_defaults_to_all_and_target_click_has_zero_drift() {
        let desktop = mixed_dpi_l_shaped_desktop();
        desktop.set_uia_elements(vec![
            UiaElementInfo {
                name: "Start".into(),
                control_type: "Button".into(),
                automation_id: "StartBtn2".into(),
                rect: [1170, -60, 1230, 0],
                center: [1200, -30],
                is_enabled: true,
                has_keyboard_focus: false,
                monitor: Some("\\\\.\\DISPLAY2".into()),
            },
            UiaElementInfo {
                name: "Start".into(),
                control_type: "Button".into(),
                automation_id: "StartButton".into(),
                rect: [412, 1021, 470, 1081],
                center: [441, 1051],
                is_enabled: true,
                has_keyboard_focus: false,
                monitor: Some("\\\\.\\DISPLAY1".into()),
            },
        ]);

        let spy = Arc::new(ScopeSpyBackend::new(desktop.clone()));
        let (mut writer, reader) = io::duplex(65536);
        let (out_writer, out_reader) = io::duplex(65536);
        let backend: Arc<dyn DesktopBackend> = spy.clone();
        let mcp_handle =
            tokio::spawn(serve_mcp_with(backend, reader, out_writer, test_mcp_targets()));
        let mut lines = BufReader::new(out_reader).lines();

        // 1. desktop_locate(name="Start", monitor="\\\\.\\DISPLAY1") with omitted scope must default scope to "all".
        let loc_resp = call_mcp_tool(
            &mut writer,
            &mut lines,
            1,
            "desktop_locate",
            json!({ "name": "Start", "monitor": "\\\\.\\DISPLAY1" }),
        )
        .await;
        assert_ne!(loc_resp["result"]["isError"], json!(true), "{loc_resp}");
        let loc_body: Value =
            serde_json::from_str(loc_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(loc_body["count"], 1, "{loc_body}");
        assert_eq!(loc_body["elements"][0]["automation_id"], "StartButton");
        assert_eq!(loc_body["elements"][0]["monitor"], "\\\\.\\DISPLAY1");
        assert_eq!(loc_body["elements"][0]["center"], json!([441, 1051]));

        // 2. desktop_act(click, target={uia_name:"Start", scope:"taskbar", monitor:"\\\\.\\DISPLAY1"}) hits exact (441, 1051).
        let act_resp = call_mcp_tool(
            &mut writer,
            &mut lines,
            2,
            "desktop_act",
            json!({
                "action": "click",
                "target": {
                    "uia_name": "Start",
                    "scope": "taskbar",
                    "monitor": "\\\\.\\DISPLAY1"
                }
            }),
        )
        .await;
        assert_ne!(act_resp["result"]["isError"], json!(true), "{act_resp}");
        let act_report: Value =
            serde_json::from_str(act_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(act_report["status"], "ok", "{act_report}");
        assert_eq!(act_report["requested"]["phys"], json!([441, 1051]));
        assert_eq!(act_report["actual"]["phys"], json!([441, 1051]));
        assert_eq!(act_report["actual"]["error_px"], json!(0.0));
        assert_eq!(act_report["under_pointer"]["automation_id"], "StartButton");

        assert_eq!(
            spy.calls(),
            vec![
                ("all".to_string(), Some("\\\\.\\DISPLAY1".to_string())),
                ("taskbar".to_string(), Some("\\\\.\\DISPLAY1".to_string())),
            ]
        );

        let v_bounds = Rect {
            x: 0,
            y: -2160,
            width: 5176,
            height: 3240,
        };
        let clicked_exact = desktop.recorded().iter().any(|p| {
            matches!(
                p,
                Primitive::Click { point, .. } if point.to_pixel(v_bounds).ok() == Some((441, 1051))
            )
        });
        assert!(
            clicked_exact,
            "expected click at exact element center (441, 1051) with zero +/-1px drift"
        );

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn desktop_act_session_duration_secs_clamps_to_min_and_extends_cooldown() {
        let desktop = Arc::new(FakeDesktop::new());

        let (ws_tx, mut ws_rx) = tokio::sync::broadcast::channel::<String>(32);
        let bridge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge_addr = bridge_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = bridge_listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim().to_string();
                    if !trimmed.is_empty() {
                        let _ = ws_tx.send(trimmed);
                    }
                    line.clear();
                }
            }
        });

        let (client_in, server_in) = io::duplex(8192);
        let (server_out, client_out) = io::duplex(8192);
        let targets = McpTargets {
            bridge_addr: Some(bridge_addr.to_string()),
            agent_config_path: None,
            cursor_udp_addr: None,
            enable_os_cursor: false,
            cooldown_duration: Duration::from_millis(50),
            cursor_restore_duration: Duration::from_millis(50),
        };

        let backend_dyn: Arc<dyn DesktopBackend> = desktop.clone();
        let mcp_handle = tokio::spawn(serve_mcp_with(backend_dyn, server_in, server_out, targets));

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        writer
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();

        let act1_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": {
                    "action": "move",
                    "x": 0.5,
                    "y": 0.5,
                    "session_duration_secs": 1
                }
            }
        });
        writer
            .write_all(format!("{act1_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let act1: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert!(act1["result"]["isError"].is_null(), "act1 failed: {act1}");

        // Wait longer than the initial 50ms cooldown; because session_duration_secs=1
        // is clamped to MIN_SESSION_SECS (10s), standby must NOT be emitted yet.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut saw_standby = false;
        while let Ok(msg) = ws_rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&msg) {
                if v["active"] == false && v["phase"] == "standby" {
                    saw_standby = true;
                }
            }
        }
        assert!(
            !saw_standby,
            "session_duration_secs=1 should clamp to 10s and not revert to standby after 150ms"
        );

        let act2_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "desktop_act",
                "arguments": {
                    "action": "move",
                    "x": 0.6,
                    "y": 0.6,
                    "session_duration_secs": 120
                }
            }
        });
        writer
            .write_all(format!("{act2_req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let act2: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert!(act2["result"]["isError"].is_null());

        drop(writer);
        mcp_handle.await.unwrap().unwrap();
    }
}
