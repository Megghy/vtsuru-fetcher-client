// 开放 RPC 中继服务 (HTTP /health + WebSocket /rpc)
//
// 仅做哑管道中继: 绑定 127.0.0.1:19304，把 WS 连接生命周期和消息转发给主 webview，
// 真正的 birpc 方法注册和权限控制都在前端 useFetcherRpcServer.ts 中完成。

use crate::ffmpeg_jobs::FFMPEG_JOBS;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

pub const RPC_PORT: u16 = 19304;
const FFMPEG_STDIN_PATH: &str = "/media/jobs/{job_id}/stdin";
const FFMPEG_STDOUT_PATH: &str = "/media/jobs/{job_id}/stdout";
const FFMPEG_STDERR_PATH: &str = "/media/jobs/{job_id}/stderr";

// 生产环境仅放行 https 协议的白名单来源
const HTTPS_ONLY_ORIGIN_HOSTS: &[&str] = &["vtsuru.suki.club", "vtsuru.live"];
// Tauri 内部源允许 http / https
const TAURI_ORIGIN_HOSTS: &[&str] = &["tauri.localhost"];
// 本地回环开发源：Release 下仅允许 dev 端口 5100
const LOOPBACK_ORIGIN_HOSTS: &[&str] = &["localhost", "127.0.0.1"];
const DEV_ORIGIN_PORT: u16 = 5100;

fn parse_authority(authority: &str) -> Option<(String, Option<u16>)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('[')
        || authority.contains(']')
        || authority.contains('\\')
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    if let Some((host, port_str)) = authority.split_once(':') {
        if host.is_empty()
            || port_str.is_empty()
            || port_str.contains(':')
            || !port_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some((host.to_ascii_lowercase(), Some(port)))
    } else {
        Some((authority.to_ascii_lowercase(), None))
    }
}

fn is_origin_allowed_with_mode(origin: &str, allow_empty: bool, is_debug: bool) -> bool {
    if origin.is_empty() {
        return allow_empty;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let Some((host, port)) = parse_authority(rest) else {
        return false;
    };

    if TAURI_ORIGIN_HOSTS.contains(&host.as_str()) {
        return true;
    }
    if LOOPBACK_ORIGIN_HOSTS.contains(&host.as_str()) {
        return if is_debug {
            true
        } else {
            port == Some(DEV_ORIGIN_PORT)
        };
    }
    scheme == "https"
        && HTTPS_ONLY_ORIGIN_HOSTS.contains(&host.as_str())
        && (port.is_none() || port == Some(443))
}

pub(crate) fn is_origin_allowed(origin: &str, allow_empty: bool) -> bool {
    is_origin_allowed_with_mode(origin, allow_empty, cfg!(debug_assertions))
}

pub(crate) fn is_loopback_host_header(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((host, port)) = parse_authority(raw) else {
        return false;
    };
    LOOPBACK_ORIGIN_HOSTS.contains(&host.as_str()) && port == Some(RPC_PORT)
}

async fn enforce_loopback_host(req: Request, next: Next) -> Response {
    if !is_loopback_host_header(req.headers()) {
        return (StatusCode::FORBIDDEN, "invalid host").into_response();
    }
    next.run(req).await
}

#[derive(Clone, Serialize)]
struct OpenPayload {
    conn_id: String,
    origin: String,
}

#[derive(Clone, Serialize)]
struct MessagePayload {
    conn_id: String,
    data: String,
}

#[derive(Clone, Serialize)]
struct ClosePayload {
    conn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcServerStatus {
    pub running: bool,
    pub port: u16,
    pub connection_count: usize,
    pub last_error: Option<String>,
}

type ConnMap = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Message>>>>;

pub struct RpcServerManager {
    running: Arc<Mutex<bool>>,
    last_error: Arc<Mutex<Option<String>>>,
    app_handle: Arc<Mutex<Option<AppHandle>>>,
    connections: ConnMap,
    conn_seq: AtomicU64,
}

impl RpcServerManager {
    pub fn new() -> Self {
        RpcServerManager {
            running: Arc::new(Mutex::new(false)),
            last_error: Arc::new(Mutex::new(None)),
            app_handle: Arc::new(Mutex::new(None)),
            connections: Arc::new(Mutex::new(HashMap::new())),
            conn_seq: AtomicU64::new(1),
        }
    }

    pub fn start(&self, app_handle: AppHandle) {
        {
            let mut running = self.running.lock();
            if *running {
                return;
            }
            *running = true;
            *self.last_error.lock() = None;
            *self.app_handle.lock() = Some(app_handle);
        }

        let connections = self.connections.clone();
        let app_handle_arc = self.app_handle.clone();
        let running_arc = self.running.clone();
        let last_error_arc = self.last_error.clone();

        thread::spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    let msg = format!("创建 RPC Tokio 运行时失败: {e}");
                    log::error!("[RPC] {msg}");
                    *last_error_arc.lock() = Some(msg);
                    *running_arc.lock() = false;
                    return;
                }
            };
            rt.block_on(async move {
                let state = AppState {
                    connections,
                    app_handle: app_handle_arc,
                };
                let app = Router::new()
                    .route("/health", get(health_handler).options(preflight_handler))
                    .route("/rpc", get(ws_handler))
                    .route(FFMPEG_STDIN_PATH, get(ffmpeg_stdin_handler))
                    .route(FFMPEG_STDOUT_PATH, get(ffmpeg_stdout_handler))
                    .route(FFMPEG_STDERR_PATH, get(ffmpeg_stderr_handler))
                    .route(
                        "/media/local-file",
                        get(crate::media_server::local_file_handler)
                            .options(crate::media_server::local_file_handler),
                    )
                    .route(
                        "/media/proxy-stream",
                        get(crate::media_server::proxy_stream_handler)
                            .options(crate::media_server::proxy_stream_handler),
                    )
                    .route(
                        "/fs/file",
                        get(crate::media_server::scoped_file_handler)
                            .options(crate::media_server::scoped_file_handler),
                    )
                    .route(
                        "/proxy",
                        get(crate::media_server::proxy_stream_handler)
                            .options(crate::media_server::proxy_stream_handler),
                    )
                    .layer(middleware::from_fn(enforce_loopback_host))
                    .with_state(state);

                let addr = format!("127.0.0.1:{}", RPC_PORT);
                match tokio::net::TcpListener::bind(&addr).await {
                    Ok(listener) => {
                        log::info!("[RPC] 开放接口已启动 http://{}", addr);
                        if let Err(e) = axum::serve(listener, app).await {
                            let msg = format!("服务器异常退出: {e}");
                            log::error!("[RPC] {msg}");
                            *last_error_arc.lock() = Some(msg);
                            *running_arc.lock() = false;
                        }
                    }
                    Err(e) => {
                        let msg =
                            format!("端口 {} 绑定失败（可能被其他程序占用）: {}", RPC_PORT, e);
                        log::error!("[RPC] {msg}");
                        *last_error_arc.lock() = Some(msg);
                        *running_arc.lock() = false;
                    }
                }
            });
        });
    }

    pub fn send(&self, conn_id: &str, data: String) -> Result<(), String> {
        let conns = self.connections.lock();
        let sender = conns
            .get(conn_id)
            .ok_or_else(|| format!("连接不存在: {}", conn_id))?;
        sender
            .send(Message::Text(data.into()))
            .map_err(|e| format!("发送失败: {}", e))
    }

    pub fn close(&self, conn_id: &str) -> Result<(), String> {
        let conns = self.connections.lock();
        let sender = conns
            .get(conn_id)
            .ok_or_else(|| format!("连接不存在: {}", conn_id))?;
        let _ = sender.send(Message::Close(None));
        Ok(())
    }

    pub fn get_status(&self) -> RpcServerStatus {
        RpcServerStatus {
            running: *self.running.lock(),
            port: RPC_PORT,
            connection_count: self.connections.lock().len(),
            last_error: self.last_error.lock().clone(),
        }
    }

    fn next_conn_id(&self) -> String {
        format!("c{}", self.conn_seq.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone)]
struct AppState {
    connections: ConnMap,
    app_handle: Arc<Mutex<Option<AppHandle>>>,
}

impl AppState {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
        if let Some(handle) = self.app_handle.lock().as_ref() {
            let _ = handle.emit(event, payload);
        }
    }
}

fn cors_headers(origin: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if is_origin_allowed(origin, false) {
        if let Ok(v) = HeaderValue::from_str(origin) {
            headers.insert("access-control-allow-origin", v);
            headers.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
        }
    }
    headers.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, POST, HEAD, OPTIONS"),
    );
    headers.insert("vary", HeaderValue::from_static("Origin"));
    headers
}

async fn health_handler(headers: HeaderMap) -> impl IntoResponse {
    let origin = origin_of(&headers);
    (
        cors_headers(&origin),
        axum::Json(serde_json::json!({
            "name": "vtsuru-fetcher-client",
            "version": env!("CARGO_PKG_VERSION"),
            "rpc": true,
            "apiLevel": crate::tool_manager::CLIENT_API_LEVEL,
            "features": crate::tool_manager::builtin_feature_list(),
        })),
    )
}

async fn preflight_handler(headers: HeaderMap) -> impl IntoResponse {
    let origin = origin_of(&headers);
    (StatusCode::NO_CONTENT, cors_headers(&origin))
}

fn origin_of(headers: &HeaderMap) -> String {
    headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let origin = origin_of(&headers);
    if !is_origin_allowed(&origin, false) {
        log::warn!("[RPC] 拒绝未授权来源: '{}'", origin);
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state, origin))
}

#[derive(Deserialize)]
struct FfmpegPipeQuery {
    token: String,
}

async fn ffmpeg_stdin_handler(
    ws: WebSocketUpgrade,
    Path(job_id): Path<String>,
    Query(query): Query<FfmpegPipeQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !is_origin_allowed(&origin_of(&headers), false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(stdin) = FFMPEG_JOBS.stdin(&job_id, &query.token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.on_upgrade(move |socket| async move {
        let (_, mut receiver) = socket.split();
        while let Some(Ok(message)) = receiver.next().await {
            match message {
                Message::Binary(chunk) => {
                    if stdin.send(chunk.to_vec()).await.is_err() {
                        return;
                    }
                }
                Message::Close(_) => return,
                _ => {}
            }
        }
    })
}

async fn ffmpeg_stdout_handler(
    ws: WebSocketUpgrade,
    Path(job_id): Path<String>,
    Query(query): Query<FfmpegPipeQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !is_origin_allowed(&origin_of(&headers), false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(mut stdout) = FFMPEG_JOBS.take_stdout(&job_id, &query.token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.on_upgrade(move |socket| async move {
        let (mut sender, _) = socket.split();
        while let Some(chunk) = stdout.recv().await {
            if sender.send(Message::Binary(chunk.into())).await.is_err() {
                return;
            }
        }
        let _ = sender.send(Message::Close(None)).await;
    })
}

async fn ffmpeg_stderr_handler(
    ws: WebSocketUpgrade,
    Path(job_id): Path<String>,
    Query(query): Query<FfmpegPipeQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !is_origin_allowed(&origin_of(&headers), false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(mut stderr) = FFMPEG_JOBS.take_stderr(&job_id, &query.token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.on_upgrade(move |socket| async move {
        let (mut sender, _) = socket.split();
        while let Some(line) = stderr.recv().await {
            if sender.send(Message::Text(line.into())).await.is_err() {
                return;
            }
        }
        let _ = sender.send(Message::Close(None)).await;
    })
}

async fn handle_socket(socket: WebSocket, state: AppState, origin: String) {
    let conn_id = RPC_SERVER.next_conn_id();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();

    state.connections.lock().insert(conn_id.clone(), out_tx);
    state.emit(
        "rpc://open",
        OpenPayload {
            conn_id: conn_id.clone(),
            origin,
        },
    );

    let send_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => state.emit(
                "rpc://message",
                MessagePayload {
                    conn_id: conn_id.clone(),
                    data: text.to_string(),
                },
            ),
            Message::Close(_) => break,
            _ => {}
        }
    }

    send_task.abort();
    state.connections.lock().remove(&conn_id);
    state.emit("rpc://close", ClosePayload { conn_id });
}

lazy_static::lazy_static! {
    pub static ref RPC_SERVER: RpcServerManager = RpcServerManager::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructs_router_with_parameterized_ffmpeg_routes() {
        let _: Router = Router::new()
            .route(FFMPEG_STDIN_PATH, get(|| async { StatusCode::OK }))
            .route(FFMPEG_STDOUT_PATH, get(|| async { StatusCode::OK }))
            .route(FFMPEG_STDERR_PATH, get(|| async { StatusCode::OK }));
    }

    #[test]
    fn enforces_origin_policy() {
        assert!(is_origin_allowed("https://vtsuru.suki.club", false));
        assert!(is_origin_allowed("https://vtsuru.live", false));
        assert!(is_origin_allowed("https://vtsuru.live:443", false));
        assert!(!is_origin_allowed("http://vtsuru.live", false));
        assert!(!is_origin_allowed("http://vtsuru.suki.club", false));
        assert!(!is_origin_allowed("https://vtsuru.live:8443", false));
        assert!(!is_origin_allowed("https://vtsuru.live.evil.com", false));
        assert!(!is_origin_allowed("https://evil.com@vtsuru.live", false));
        assert!(!is_origin_allowed("https://vtsuru.live:abc", false));
        assert!(!is_origin_allowed("https://vtsuru.live:99999", false));
        assert!(!is_origin_allowed("https://vtsuru.live:", false));
        assert!(!is_origin_allowed("https://vtsuru.live:443/path", false));
        assert!(!is_origin_allowed("http://localhost:5100:80", false));
        assert!(!is_origin_allowed("http://localhost:0", false));
        assert!(is_origin_allowed_with_mode("http://localhost:5100", false, false));
        assert!(is_origin_allowed_with_mode("http://127.0.0.1:5100", false, false));
        assert!(!is_origin_allowed_with_mode("http://localhost:8080", false, false));
        assert!(!is_origin_allowed_with_mode("http://127.0.0.1", false, false));
        assert!(is_origin_allowed_with_mode("http://localhost:8080", false, true));
        assert!(is_origin_allowed_with_mode("https://tauri.localhost", false, false));
        assert!(is_origin_allowed_with_mode("http://tauri.localhost", false, false));
        assert!(!is_origin_allowed("", false));
        assert!(is_origin_allowed("", true));
    }

    #[test]
    fn enforces_loopback_host_header() {
        let mut ok_ip = HeaderMap::new();
        ok_ip.insert(header::HOST, HeaderValue::from_static("127.0.0.1:19304"));
        assert!(is_loopback_host_header(&ok_ip));

        let mut ok_name = HeaderMap::new();
        ok_name.insert(header::HOST, HeaderValue::from_static("localhost:19304"));
        assert!(is_loopback_host_header(&ok_name));

        let mut wrong_port = HeaderMap::new();
        wrong_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(!is_loopback_host_header(&wrong_port));

        let mut rebind = HeaderMap::new();
        rebind.insert(header::HOST, HeaderValue::from_static("evil.example.com:19304"));
        assert!(!is_loopback_host_header(&rebind));

        assert!(!is_loopback_host_header(&HeaderMap::new()));
    }
}
