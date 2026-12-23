use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Query;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream;
use lazy_static::lazy_static;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

use crate::ffmpeg_jobs::constant_time_eq;
use crate::paths::get_app_data_dir;
use crate::rpc_server::{is_origin_allowed, RPC_PORT};

const AUDIO_EXTS: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma"];
const MAX_PROXY_ENTRIES: usize = 500;
const PROXY_TTL: Duration = Duration::from_secs(6 * 3600);
const LOCAL_READ_CHUNK: usize = 64 * 1024;
const MAX_HOST_HTTP_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSRF_REDIRECTS: usize = 5;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaServerInfo {
    pub base_url: String,
    pub token: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalAudioEntry {
    pub file_id: String,
    pub dir_root: String,
    pub relative_path: String,
    pub file_name: String,
    pub ext: String,
    pub size: u64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpRequest {
    pub url: String,
    pub method: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub body_text: Option<String>,
    pub body_base64: Option<String>,
    pub timeout_ms: Option<u64>,
    pub response_type: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpResponse {
    pub status: u16,
    pub ok: bool,
    pub final_url: String,
    pub headers: HashMap<String, String>,
    pub body_text: Option<String>,
    pub body_base64: Option<String>,
}

#[derive(Clone)]
struct IndexedLocalFile {
    path: PathBuf,
    entry: LocalAudioEntry,
}

#[derive(Clone, Default)]
struct ScopedFsIndex {
    authorized_dirs: Vec<PathBuf>,
    files_by_id: HashMap<String, IndexedLocalFile>,
    id_by_rel_path: HashMap<String, String>,
    id_by_fingerprint: HashMap<String, String>,
    id_by_file_name: HashMap<String, String>,
}

#[derive(Clone)]
struct ProxyStreamSpec {
    url: String,
    headers: HashMap<String, String>,
    content_type_hint: Option<String>,
    created_at: Instant,
}

struct MediaServerState {
    token: String,
    scopes: RwLock<HashMap<String, ScopedFsIndex>>,
    proxy_streams: RwLock<HashMap<String, ProxyStreamSpec>>,
}

struct ResolvedTarget {
    resolve_host: String,
    is_ip_literal: bool,
    addrs: Vec<SocketAddr>,
}

fn build_ssrf_safe_client(target: &ResolvedTarget, timeout: Duration) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    if !target.is_ip_literal {
        // 钉死经校验的 IP 地址，消除 DNS Rebinding TOCTOU
        builder = builder.resolve_to_addrs(&target.resolve_host, &target.addrs);
    }
    builder
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败: {e}"))
}

lazy_static! {
    static ref MEDIA_STATE: MediaServerState = MediaServerState {
        token: Uuid::new_v4().simple().to_string(),
        scopes: RwLock::new(HashMap::new()),
        proxy_streams: RwLock::new(HashMap::new()),
    };
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[(b0 >> 2) & 0x3f] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

fn decode_base64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.len() % 4 != 0 {
        return Err("Base64 长度无效".to_string());
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.chunks_exact(4).enumerate() {
        let pad = usize::from(chunk[2] == b'=') + usize::from(chunk[3] == b'=');
        if pad > 0 && idx + 1 != cleaned.len() / 4 {
            return Err("Base64 填充位置无效".to_string());
        }
        let a = decode_base64_val(chunk[0]).ok_or_else(|| "Base64 字符无效".to_string())?;
        let b = decode_base64_val(chunk[1]).ok_or_else(|| "Base64 字符无效".to_string())?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            decode_base64_val(chunk[2]).ok_or_else(|| "Base64 字符无效".to_string())?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            decode_base64_val(chunk[3]).ok_or_else(|| "Base64 字符无效".to_string())?
        };

        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            out.push(((b & 0x0f) << 4) | (c >> 2));
        }
        if chunk[3] != b'=' {
            out.push(((c & 0x03) << 6) | d);
        }
    }
    Ok(out)
}

fn normalize_scope(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let effective = if trimmed.is_empty() { "music" } else { trimmed };
    if effective.len() > 32
        || !effective
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效目录作用域标识".to_string());
    }
    Ok(effective.to_ascii_lowercase())
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _d] = v4.octets();
            a == 0 // 0.0.0.0/8
                || a == 10 // 10.0.0.0/8
                || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10
                || a == 127 // 127.0.0.0/8
                || (a == 169 && b == 254) // 169.254.0.0/16
                || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12
                || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24
                || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24
                || (a == 192 && b == 168) // 192.168.0.0/16
                || (a == 198 && (18..=19).contains(&b)) // 198.18.0.0/15
                || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24
                || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24
                || a >= 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved/broadcast
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(mapped));
            }
            let segs = v6.segments();
            // Deprecated IPv4-compatible ::/96 and NAT64 64:ff9b::/96
            let is_ipv4_compat = segs[0..6] == [0; 6];
            let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0; 4];
            if is_ipv4_compat || is_nat64 {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_forbidden_ip(IpAddr::V4(embedded));
            }
            let is_6to4 = segs[0] == 0x2002;
            let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
            let is_doc = segs[0] == 0x2001 && segs[1] == 0x0db8;
            let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_multicast = (segs[0] & 0xff00) == 0xff00;
            is_6to4 || is_teredo || is_doc || is_unique_local || is_link_local || is_multicast
        }
    }
}

fn is_forbidden_proxy_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = lower.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        return is_forbidden_ip(ip);
    }
    false
}

fn validate_external_http_url(raw: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|e| format!("无效 URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("不支持的协议: {other}")),
    }
    let host = parsed.host_str().ok_or_else(|| "缺少主机名".to_string())?;
    if is_forbidden_proxy_host(host) {
        return Err("禁止访问内网或本地地址".to_string());
    }
    Ok(parsed)
}

async fn ensure_url_ssrf_safe(url: &reqwest::Url) -> Result<ResolvedTarget, String> {
    validate_external_http_url(url.as_str())?;
    let host = url.host_str().ok_or_else(|| "缺少主机名".to_string())?;
    let resolve_host = host.trim_matches(|c| c == '[' || c == ']').to_string();
    let lookup_name = resolve_host.trim_end_matches('.').to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = lookup_name.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err("禁止访问内网或本地 IP 地址".to_string());
        }
        return Ok(ResolvedTarget {
            resolve_host,
            is_ip_literal: true,
            addrs: vec![SocketAddr::new(ip, port)],
        });
    }
    let addrs = tokio::net::lookup_host((lookup_name.as_str(), port))
        .await
        .map_err(|e| format!("域名解析失败: {e}"))?;
    let mut safe_addrs = Vec::new();
    for addr in addrs {
        if is_forbidden_ip(addr.ip()) {
            return Err("目标域名解析到内网或本地地址，已被拦截".to_string());
        }
        safe_addrs.push(addr);
    }
    if safe_addrs.is_empty() {
        return Err("未能解析目标主机地址".to_string());
    }
    Ok(ResolvedTarget {
        resolve_host,
        is_ip_literal: false,
        addrs: safe_addrs,
    })
}

enum SsrfSendError {
    Blocked(String),
    Upstream(String),
}

async fn send_ssrf_safe_request(
    initial_url: reqwest::Url,
    mut method: reqwest::Method,
    mut headers: reqwest::header::HeaderMap,
    mut body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<reqwest::Response, SsrfSendError> {
    let mut current_url = initial_url;
    let deadline = Instant::now() + timeout;
    for hop in 0..=MAX_SSRF_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SsrfSendError::Upstream("请求超时".to_string()));
        }
        let target = tokio::time::timeout(remaining, ensure_url_ssrf_safe(&current_url))
            .await
            .map_err(|_| SsrfSendError::Upstream("域名解析超时".to_string()))?
            .map_err(SsrfSendError::Blocked)?;

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SsrfSendError::Upstream("请求超时".to_string()));
        }
        let client = build_ssrf_safe_client(&target, remaining).map_err(SsrfSendError::Upstream)?;
        let mut req_builder = client
            .request(method.clone(), current_url.clone())
            .headers(headers.clone());
        if let Some(ref bytes) = body {
            req_builder = req_builder.body(bytes.clone());
        }
        let resp = tokio::time::timeout(remaining, req_builder.send())
            .await
            .map_err(|_| SsrfSendError::Upstream("请求超时".to_string()))?
            .map_err(|e| SsrfSendError::Upstream(e.to_string()))?;

        let status = resp.status();
        let is_redirect = matches!(
            status,
            reqwest::StatusCode::MOVED_PERMANENTLY
                | reqwest::StatusCode::FOUND
                | reqwest::StatusCode::SEE_OTHER
                | reqwest::StatusCode::TEMPORARY_REDIRECT
                | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        if !is_redirect {
            return Ok(resp);
        }
        if hop == MAX_SSRF_REDIRECTS {
            return Err(SsrfSendError::Blocked("重定向次数过多".to_string()));
        }
        let Some(location) = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        else {
            return Ok(resp);
        };
        let next_url = current_url
            .join(location)
            .map_err(|e| SsrfSendError::Blocked(format!("重定向 URL 无效: {e}")))?;
        validate_external_http_url(next_url.as_str()).map_err(SsrfSendError::Blocked)?;

        if next_url.origin() != current_url.origin() {
            headers.remove(reqwest::header::AUTHORIZATION);
            headers.remove(reqwest::header::COOKIE);
            headers.remove(reqwest::header::PROXY_AUTHORIZATION);
        }
        match status {
            reqwest::StatusCode::SEE_OTHER => {
                if method != reqwest::Method::HEAD {
                    method = reqwest::Method::GET;
                }
                body = None;
            }
            reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::FOUND => {
                if method == reqwest::Method::POST {
                    method = reqwest::Method::GET;
                    body = None;
                }
            }
            _ => {}
        }
        current_url = next_url;
    }
    Err(SsrfSendError::Blocked("重定向次数过多".to_string()))
}

fn validate_authorized_dir(canonical: &Path) -> Result<(), String> {
    let raw_str = canonical.to_string_lossy();
    let normalized = raw_str.strip_prefix(r"\\?\").unwrap_or(&raw_str);
    let normalized_path = Path::new(normalized);

    if normalized_path.parent().is_none() {
        return Err("禁止授权文件系统或驱动器根目录".to_string());
    }

    const SENSITIVE_DIR_NAMES: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", ".azure", ".gcloud"];
    for comp in normalized_path.components() {
        if let Component::Normal(part) = comp {
            let name = part.to_string_lossy().to_ascii_lowercase();
            if SENSITIVE_DIR_NAMES.contains(&name.as_str()) {
                return Err(format!("禁止授权敏感凭据目录: {name}"));
            }
        }
    }

    let vault_dir = get_app_data_dir().join("vault");
    let vault_cmp = std::fs::canonicalize(&vault_dir).unwrap_or(vault_dir);
    let vault_str = vault_cmp.to_string_lossy();
    let vault_norm = vault_str.strip_prefix(r"\\?\").unwrap_or(&vault_str);
    let vault_norm_path = Path::new(vault_norm);

    if cfg!(target_os = "windows") {
        let dir_lower = normalized.to_ascii_lowercase();
        let vault_lower = vault_norm.to_ascii_lowercase();
        let dir_trimmed = dir_lower.trim_end_matches('\\');
        let vault_trimmed = vault_lower.trim_end_matches('\\');
        if dir_trimmed == vault_trimmed
            || dir_trimmed.starts_with(&format!("{vault_trimmed}\\"))
            || vault_trimmed.starts_with(&format!("{dir_trimmed}\\"))
        {
            return Err("禁止授权客户端凭据存储目录或其上级目录".to_string());
        }
    } else if normalized_path == vault_norm_path
        || normalized_path.starts_with(vault_norm_path)
        || vault_norm_path.starts_with(normalized_path)
    {
        return Err("禁止授权客户端凭据存储目录或其上级目录".to_string());
    }

    Ok(())
}

fn canonicalize_dir(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("目录路径不能为空".to_string());
    }
    let path = PathBuf::from(trimmed);
    let canonical =
        std::fs::canonicalize(&path).map_err(|e| format!("无法访问目录 {}: {}", trimmed, e))?;
    if !canonical.is_dir() {
        return Err(format!("路径不是目录: {}", trimmed));
    }
    validate_authorized_dir(&canonical)?;
    Ok(canonical)
}

fn fnv1a_64_update(hash: &mut u64, data: &[u8]) {
    for &b in data {
        *hash ^= b as u64;
        *hash = hash.wrapping_mul(1099511628211);
    }
}

fn compute_fast_fingerprint(path: &Path, size: u64) -> String {
    use std::io::{Read, Seek};
    let mut hash: u64 = 14695981039346656037;
    fnv1a_64_update(&mut hash, &size.to_le_bytes());

    if let Ok(mut file) = std::fs::File::open(path) {
        let mut buf = vec![0u8; 64 * 1024];
        if let Ok(n) = file.read(&mut buf) {
            fnv1a_64_update(&mut hash, &buf[..n]);
        }
        if size > 64 * 1024 {
            let tail_offset = size.saturating_sub(64 * 1024);
            if file.seek(SeekFrom::Start(tail_offset)).is_ok() {
                if let Ok(n) = file.read(&mut buf) {
                    fnv1a_64_update(&mut hash, &buf[..n]);
                }
            }
        }
    }
    format!("{:016x}-{}", hash, size)
}

fn walk_scoped_files(
    root: &Path,
    current: &Path,
    allowed_exts: Option<&[String]>,
    with_fingerprint: bool,
    out: &mut Vec<IndexedLocalFile>,
) {
    let Ok(entries) = std::fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let dir_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if dir_name.starts_with('.') || dir_name == "node_modules" {
                continue;
            }
            walk_scoped_files(root, &path, allowed_exts, with_fingerprint, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if let Some(exts) = allowed_exts {
            if !exts.iter().any(|allowed| allowed == &ext) {
                continue;
            }
        }
        let Ok(canonical_file) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !canonical_file.starts_with(root) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size = meta.len();
        let rel = canonical_file
            .strip_prefix(root)
            .unwrap_or(&canonical_file)
            .to_string_lossy()
            .replace('\\', "/");
        let file_name = canonical_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let fingerprint = if with_fingerprint {
            compute_fast_fingerprint(&canonical_file, size)
        } else {
            format!("sz-{size}")
        };
        let file_id = format!("{:016x}", {
            let mut h: u64 = 14695981039346656037;
            fnv1a_64_update(&mut h, rel.as_bytes());
            fnv1a_64_update(&mut h, fingerprint.as_bytes());
            h
        });
        out.push(IndexedLocalFile {
            path: canonical_file,
            entry: LocalAudioEntry {
                file_id,
                dir_root: root.to_string_lossy().to_string(),
                relative_path: rel,
                file_name,
                ext,
                size,
                fingerprint,
            },
        });
    }
}

#[tauri::command]
pub fn get_media_server_info() -> MediaServerInfo {
    MediaServerInfo {
        base_url: format!("http://127.0.0.1:{}", RPC_PORT),
        token: MEDIA_STATE.token.clone(),
    }
}

#[tauri::command]
pub fn host_get_authorized_dirs(scope: String) -> Result<Vec<String>, String> {
    let scope = normalize_scope(&scope)?;
    let map = MEDIA_STATE.scopes.read();
    let list = map
        .get(&scope)
        .map(|idx| {
            idx.authorized_dirs
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    Ok(list)
}

#[tauri::command]
pub fn host_set_authorized_dirs(scope: String, dirs: Vec<String>) -> Result<Vec<String>, String> {
    let scope = normalize_scope(&scope)?;
    let mut canonical_dirs = Vec::new();
    for dir in dirs {
        if dir.trim().is_empty() {
            continue;
        }
        let c = canonicalize_dir(&dir)?;
        if !canonical_dirs.contains(&c) {
            canonical_dirs.push(c);
        }
    }
    let result: Vec<String> = canonical_dirs
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    let mut map = MEDIA_STATE.scopes.write();
    let entry = map.entry(scope).or_default();
    entry.authorized_dirs = canonical_dirs;
    Ok(result)
}

#[tauri::command]
pub fn host_scan_authorized_dirs(
    scope: String,
    dirs: Option<Vec<String>>,
    extensions: Option<Vec<String>>,
    with_fingerprint: Option<bool>,
) -> Result<Vec<LocalAudioEntry>, String> {
    let scope_key = normalize_scope(&scope)?;
    if let Some(d) = dirs {
        host_set_authorized_dirs(scope_key.clone(), d)?;
    }

    let auth_dirs = {
        let map = MEDIA_STATE.scopes.read();
        map.get(&scope_key)
            .map(|idx| idx.authorized_dirs.clone())
            .unwrap_or_default()
    };

    let normalized_exts: Option<Vec<String>> = match extensions {
        Some(list) => {
            let cleaned: Vec<String> = list
                .into_iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        }
        None if scope_key == "music" => {
            Some(AUDIO_EXTS.iter().map(|s| (*s).to_string()).collect())
        }
        None => None,
    };

    let compute_fp = with_fingerprint.unwrap_or(true);
    let mut indexed = Vec::new();
    for root in &auth_dirs {
        if root.is_dir() {
            walk_scoped_files(
                root,
                root,
                normalized_exts.as_deref(),
                compute_fp,
                &mut indexed,
            );
        }
    }

    let mut by_id = HashMap::with_capacity(indexed.len());
    let mut by_rel = HashMap::with_capacity(indexed.len());
    let mut by_fp = HashMap::with_capacity(indexed.len());
    let mut by_name = HashMap::with_capacity(indexed.len());
    let mut entries = Vec::with_capacity(indexed.len());

    for item in indexed {
        let id = item.entry.file_id.clone();
        by_rel.insert(item.entry.relative_path.to_ascii_lowercase(), id.clone());
        by_fp.insert(item.entry.fingerprint.clone(), id.clone());
        by_name
            .entry(item.entry.file_name.to_ascii_lowercase())
            .or_insert_with(|| id.clone());
        entries.push(item.entry.clone());
        by_id.insert(id, item);
    }

    let mut map = MEDIA_STATE.scopes.write();
    let scope_state = map.entry(scope_key).or_default();
    scope_state.files_by_id = by_id;
    scope_state.id_by_rel_path = by_rel;
    scope_state.id_by_fingerprint = by_fp;
    scope_state.id_by_file_name = by_name;

    Ok(entries)
}

#[tauri::command]
pub fn host_resolve_authorized_file_url(
    scope: String,
    file_id: Option<String>,
    relative_path: Option<String>,
    fingerprint: Option<String>,
    file_name: Option<String>,
) -> Result<Option<String>, String> {
    let scope_key = normalize_scope(&scope)?;
    let map = MEDIA_STATE.scopes.read();
    let Some(idx) = map.get(&scope_key) else {
        return Ok(None);
    };

    let id = file_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && idx.files_by_id.contains_key(*s))
        .map(str::to_string)
        .or_else(|| {
            relative_path
                .as_deref()
                .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
                .and_then(|rel| idx.id_by_rel_path.get(&rel).cloned())
        })
        .or_else(|| {
            fingerprint
                .as_deref()
                .map(|s| s.trim().to_string())
                .and_then(|fp| idx.id_by_fingerprint.get(&fp).cloned())
        })
        .or_else(|| {
            file_name
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .and_then(|name| idx.id_by_file_name.get(&name).cloned())
        });

    Ok(id.map(|resolved_id| {
        if scope_key == "music" {
            format!(
                "http://127.0.0.1:{}/media/local-file?id={}&token={}",
                RPC_PORT, resolved_id, MEDIA_STATE.token
            )
        } else {
            format!(
                "http://127.0.0.1:{}/fs/file?scope={}&id={}&token={}",
                RPC_PORT, scope_key, resolved_id, MEDIA_STATE.token
            )
        }
    }))
}

#[tauri::command]
pub fn set_local_music_dirs(dirs: Vec<String>) -> Result<Vec<String>, String> {
    host_set_authorized_dirs("music".to_string(), dirs)
}

#[tauri::command]
pub fn scan_local_music_dirs(dirs: Option<Vec<String>>) -> Result<Vec<LocalAudioEntry>, String> {
    host_scan_authorized_dirs("music".to_string(), dirs, None, Some(true))
}

#[tauri::command]
pub fn resolve_local_audio_url(
    relative_path: Option<String>,
    fingerprint: Option<String>,
    file_name: Option<String>,
) -> Option<String> {
    host_resolve_authorized_file_url(
        "music".to_string(),
        None,
        relative_path,
        fingerprint,
        file_name,
    )
    .ok()
    .flatten()
}

fn register_proxy_internal(
    url: String,
    headers: Option<HashMap<String, String>>,
    content_type_hint: Option<String>,
    route_prefix: &str,
) -> Result<String, String> {
    let parsed = validate_external_http_url(&url)?;
    let sid = Uuid::new_v4().simple().to_string();
    let now = Instant::now();
    {
        let mut map = MEDIA_STATE.proxy_streams.write();
        map.retain(|_, v| now.duration_since(v.created_at) < PROXY_TTL);
        if map.len() >= MAX_PROXY_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(
            sid.clone(),
            ProxyStreamSpec {
                url: parsed.to_string(),
                headers: headers.unwrap_or_default(),
                content_type_hint: content_type_hint
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                created_at: now,
            },
        );
    }

    Ok(format!(
        "http://127.0.0.1:{}{}?sid={}&token={}",
        RPC_PORT, route_prefix, sid, MEDIA_STATE.token
    ))
}

#[tauri::command]
pub fn register_proxy_stream(
    url: String,
    headers: Option<HashMap<String, String>>,
) -> Result<String, String> {
    register_proxy_internal(url, headers, None, "/media/proxy-stream")
}

#[tauri::command]
pub fn host_register_proxy(
    url: String,
    headers: Option<HashMap<String, String>>,
    content_type_hint: Option<String>,
) -> Result<String, String> {
    register_proxy_internal(url, headers, content_type_hint, "/proxy")
}

fn is_likely_text_content_type(ct: &str) -> bool {
    let lower = ct.to_ascii_lowercase();
    lower.starts_with("text/")
        || lower.contains("json")
        || lower.contains("xml")
        || lower.contains("javascript")
        || lower.contains("x-www-form-urlencoded")
}

#[tauri::command]
pub async fn host_http_request(req: HostHttpRequest) -> Result<HostHttpResponse, String> {
    let parsed = validate_external_http_url(&req.url)?;

    let method_str = req
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let method = reqwest::Method::from_bytes(method_str.as_bytes())
        .map_err(|_| format!("不支持的 HTTP 方法: {method_str}"))?;

    let timeout_ms = req.timeout_ms.unwrap_or(15_000).clamp(500, 60_000);
    let mut req_headers = reqwest::header::HeaderMap::new();
    if let Some(hdrs) = req.headers {
        for (k, v) in hdrs {
            let name = k.trim();
            if name.is_empty() {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(&v),
            ) {
                req_headers.insert(hn, hv);
            }
        }
    }

    let body = if let Some(b64) = req.body_base64 {
        Some(decode_base64(&b64)?)
    } else {
        req.body_text.map(|txt| txt.into_bytes())
    };

    let mut resp = send_ssrf_safe_request(
        parsed,
        method,
        req_headers,
        body,
        Duration::from_millis(timeout_ms),
    )
    .await
    .map_err(|e| match e {
        SsrfSendError::Blocked(msg) => msg,
        SsrfSendError::Upstream(msg) => format!("宿主 HTTP 请求失败: {msg}"),
    })?;

    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let final_url = resp.url().to_string();

    let mut out_headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(val) = v.to_str() {
            out_headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
        }
    }

    let mut body_bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取响应流失败: {e}"))?
    {
        if body_bytes.len() + chunk.len() > MAX_HOST_HTTP_BYTES {
            return Err("响应体积超过 16MB 限制，请改用流代理 (/proxy)".to_string());
        }
        body_bytes.extend_from_slice(&chunk);
    }

    let resp_type = req
        .response_type
        .as_deref()
        .unwrap_or("auto")
        .to_ascii_lowercase();
    let content_type = out_headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");

    let (body_text, body_base64) = match resp_type.as_str() {
        "base64" => (None, Some(encode_base64(&body_bytes))),
        "text" => (
            Some(String::from_utf8_lossy(&body_bytes).into_owned()),
            None,
        ),
        _ => {
            let prefer_text = content_type.is_empty() || is_likely_text_content_type(content_type);
            if prefer_text {
                if let Ok(txt) = std::str::from_utf8(&body_bytes) {
                    (Some(txt.to_string()), None)
                } else {
                    (None, Some(encode_base64(&body_bytes)))
                }
            } else {
                (None, Some(encode_base64(&body_bytes)))
            }
        }
    };

    Ok(HostHttpResponse {
        status,
        ok,
        final_url,
        headers: out_headers,
        body_text,
        body_base64,
    })
}

#[derive(Deserialize)]
pub struct LocalFileQuery {
    id: String,
    token: String,
}

#[derive(Deserialize)]
pub struct ScopedFileQuery {
    scope: Option<String>,
    id: String,
    token: String,
}

#[derive(Deserialize)]
pub struct ProxyStreamQuery {
    sid: String,
    token: String,
}

fn append_media_cors(headers: &mut HeaderMap, origin: &str) {
    if !origin.is_empty() && is_origin_allowed(origin, false) {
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
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("Range"),
    );
    headers.insert(
        "access-control-expose-headers",
        HeaderValue::from_static("Content-Range, Content-Length, Accept-Ranges, Content-Type"),
    );
    headers.insert("vary", HeaderValue::from_static("Origin"));
}

fn is_active_document(content_type: &str, file_path: Option<&Path>) -> bool {
    if let Some(ext) = file_path
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
    {
        if matches!(
            ext.as_str(),
            "svg" | "html" | "htm" | "xhtml" | "xml" | "js" | "mjs" | "cjs"
        ) {
            return true;
        }
    }
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "image/svg+xml"
            | "text/html"
            | "application/xhtml+xml"
            | "text/xml"
            | "application/xml"
            | "text/javascript"
            | "application/javascript"
    )
}

fn append_security_headers(headers: &mut HeaderMap, content_type: &str, file_path: Option<&Path>) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    if is_active_document(content_type, file_path) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
}

fn guess_file_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("m4a") | Some("aac") => "audio/mp4",
        Some("ogg") | Some("opus") => "audio/ogg",
        Some("wma") => "audio/x-ms-wma",
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json; charset=utf-8",
        Some("lrc") | Some("vtt") | Some("srt") | Some("ass") | Some("txt") | Some("cube")
        | Some("shader") | Some("effect") | Some("hlsl") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn parse_byte_range(range_str: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = range_str.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (start_part, end_part) = spec.split_once('-')?;
    if start_part.is_empty() {
        let suffix: u64 = end_part.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_part.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_part.is_empty() {
        total - 1
    } else {
        end_part.parse::<u64>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn serve_scoped_file(
    method: Method,
    req_headers: HeaderMap,
    scope: &str,
    id: &str,
    token: &str,
) -> Response {
    let origin = req_headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !is_origin_allowed(origin, true) {
        return StatusCode::FORBIDDEN.into_response();
    }

    if method == Method::OPTIONS {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NO_CONTENT;
        append_media_cors(resp.headers_mut(), origin);
        return resp;
    }

    if !constant_time_eq(token, &MEDIA_STATE.token) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let Ok(scope_key) = normalize_scope(scope) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let (file_path, allowed_dirs) = {
        let map = MEDIA_STATE.scopes.read();
        let Some(idx) = map.get(&scope_key) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let fp = idx.files_by_id.get(id).map(|f| f.path.clone());
        (fp, idx.authorized_dirs.clone())
    };
    let Some(path) = file_path else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // 打开前重新校验符号链接与 canonicalize，防止缓存路径 TOCTOU 越权
    let Ok(sym_meta) = tokio::fs::symlink_metadata(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(canonical_path) = tokio::fs::canonicalize(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !canonical_path.is_file() || !allowed_dirs.iter().any(|dir| canonical_path.starts_with(dir))
    {
        return StatusCode::FORBIDDEN.into_response();
    }

    let Ok(mut file) = tokio::fs::File::open(&canonical_path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let total_len = meta.len();
    let mime = guess_file_mime(&canonical_path);

    let range_header = req_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());

    let (status, start, end) = if let Some(raw_range) = range_header {
        match parse_byte_range(raw_range, total_len) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", total_len)) {
                    resp.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                append_security_headers(resp.headers_mut(), mime, Some(&canonical_path));
                append_media_cors(resp.headers_mut(), origin);
                return resp;
            }
        }
    } else if total_len == 0 {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        resp.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        append_security_headers(resp.headers_mut(), mime, Some(&canonical_path));
        append_media_cors(resp.headers_mut(), origin);
        return resp;
    } else {
        (StatusCode::OK, 0, total_len - 1)
    };

    let content_len = end - start + 1;
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let limited = file.take(content_len);
        let s = stream::try_unfold(limited, |mut reader| async move {
            let mut buf = vec![0u8; LOCAL_READ_CHUNK];
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                Ok::<_, std::io::Error>(None)
            } else {
                buf.truncate(n);
                Ok(Some((Bytes::from(buf), reader)))
            }
        });
        Body::from_stream(s)
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&content_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, v);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total_len)) {
            resp.headers_mut().insert(header::CONTENT_RANGE, v);
        }
    }
    append_security_headers(resp.headers_mut(), mime, Some(&canonical_path));
    append_media_cors(resp.headers_mut(), origin);
    resp
}

pub async fn local_file_handler(
    method: Method,
    req_headers: HeaderMap,
    Query(query): Query<LocalFileQuery>,
) -> Response {
    serve_scoped_file(method, req_headers, "music", &query.id, &query.token).await
}

pub async fn scoped_file_handler(
    method: Method,
    req_headers: HeaderMap,
    Query(query): Query<ScopedFileQuery>,
) -> Response {
    serve_scoped_file(
        method,
        req_headers,
        query.scope.as_deref().unwrap_or("music"),
        &query.id,
        &query.token,
    )
    .await
}

pub async fn proxy_stream_handler(
    method: Method,
    req_headers: HeaderMap,
    Query(query): Query<ProxyStreamQuery>,
) -> Response {
    let origin = req_headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !is_origin_allowed(origin, true) {
        return StatusCode::FORBIDDEN.into_response();
    }

    if method == Method::OPTIONS {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NO_CONTENT;
        append_media_cors(resp.headers_mut(), origin);
        return resp;
    }

    if !constant_time_eq(&query.token, &MEDIA_STATE.token) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let spec = { MEDIA_STATE.proxy_streams.read().get(&query.sid).cloned() };
    let Some(spec) = spec else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(parsed_url) = validate_external_http_url(&spec.url) else {
        return StatusCode::FORBIDDEN.into_response();
    };

    let reqwest_method = if method == Method::HEAD {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut upstream_headers = reqwest::header::HeaderMap::new();
    for (k, v) in &spec.headers {
        if let (Ok(hn), Ok(hv)) = (
            reqwest::header::HeaderName::from_bytes(k.trim().as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            upstream_headers.insert(hn, hv);
        }
    }
    if let Some(range) = req_headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(range) {
            upstream_headers.insert(reqwest::header::RANGE, hv);
        }
    }

    let upstream_resp = match send_ssrf_safe_request(
        parsed_url,
        reqwest_method,
        upstream_headers,
        None,
        Duration::from_secs(180),
    )
    .await
    {
        Ok(r) => r,
        Err(SsrfSendError::Blocked(msg)) => {
            log::warn!("[MediaProxy] 已拦截不安全上游请求: {msg}");
            return StatusCode::FORBIDDEN.into_response();
        }
        Err(SsrfSendError::Upstream(e)) => {
            log::warn!("[MediaProxy] 请求上游失败: {e}");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let upstream_ct = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type = match (upstream_ct.as_deref(), spec.content_type_hint.as_deref()) {
        (Some("application/octet-stream"), Some(hint)) | (None, Some(hint)) => hint.to_string(),
        (Some(ct), _) => ct.to_string(),
        (None, None) => "audio/mpeg".to_string(),
    };
    let content_length = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_range = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let accept_ranges = upstream_resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("bytes")
        .to_string();

    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(upstream_resp.bytes_stream())
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    if let Some(len) = content_length.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, len);
    }
    if let Some(cr) = content_range.and_then(|s| HeaderValue::from_str(&s).ok()) {
        resp.headers_mut().insert(header::CONTENT_RANGE, cr);
    }
    if let Ok(ar) = HeaderValue::from_str(&accept_ranges) {
        resp.headers_mut().insert(header::ACCEPT_RANGES, ar);
    }
    append_security_headers(resp.headers_mut(), &content_type, None);
    append_media_cors(resp.headers_mut(), origin);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_external_http_urls_against_ssrf() {
        assert!(validate_external_http_url("https://api.bilibili.com/x/web-interface").is_ok());
        assert!(validate_external_http_url("http://5sing.kugou.com/song.mp3").is_ok());
        assert!(validate_external_http_url("http://127.0.0.1:19304/health").is_err());
        assert!(validate_external_http_url("http://localhost:5100").is_err());
        assert!(validate_external_http_url("http://localhost./").is_err());
        assert!(validate_external_http_url("http://sub.localhost/").is_err());
        assert!(validate_external_http_url("http://10.10.0.1/internal").is_err());
        assert!(validate_external_http_url("http://192.168.1.10/").is_err());
        assert!(validate_external_http_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_external_http_url("http://100.64.0.1/cgnat").is_err());
        assert!(validate_external_http_url("http://[::ffff:127.0.0.1]/").is_err());
        assert!(validate_external_http_url("http://[64:ff9b::127.0.0.1]/").is_err());
        assert!(validate_external_http_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn blocks_extended_ipv4_and_ipv6_ssrf_ranges() {
        for blocked in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.0.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "64:ff9b::192.168.1.1",
            "2002:7f00:0001::",
            "2001::1",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_forbidden_ip(ip), "expected blocked IP: {blocked}");
        }
        for allowed in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "64:ff9b::8.8.8.8"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "expected allowed IP: {allowed}");
        }
        assert!(is_forbidden_proxy_host("LOCALHOST."));
        assert!(is_forbidden_proxy_host("foo.localhost."));
        assert!(is_forbidden_proxy_host("service.internal."));
    }

    #[test]
    fn media_cors_omits_wildcard_for_empty_or_invalid_origin() {
        let mut h_empty = HeaderMap::new();
        append_media_cors(&mut h_empty, "");
        assert!(h_empty.get("access-control-allow-origin").is_none());

        let mut h_evil = HeaderMap::new();
        append_media_cors(&mut h_evil, "https://evil.example.com");
        assert!(h_evil.get("access-control-allow-origin").is_none());

        let mut h_ok = HeaderMap::new();
        append_media_cors(&mut h_ok, "https://vtsuru.suki.club");
        assert_eq!(
            h_ok.get("access-control-allow-origin").unwrap(),
            "https://vtsuru.suki.club"
        );
    }

    #[tokio::test]
    async fn serve_scoped_file_adds_security_headers_and_attachment_for_svg() {
        let dir = std::env::temp_dir().join(format!("vtsuru_svg_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg_path = dir.join("xss.svg");
        std::fs::write(&svg_path, b"<svg onload=alert(1)></svg>").unwrap();

        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let canonical_svg = std::fs::canonicalize(&svg_path).unwrap();
        let scope = format!("svg_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let file_id = "svg1".to_string();
        {
            let mut scopes = MEDIA_STATE.scopes.write();
            let mut files_by_id = HashMap::new();
            files_by_id.insert(
                file_id.clone(),
                IndexedLocalFile {
                    path: canonical_svg,
                    entry: LocalAudioEntry {
                        file_id: file_id.clone(),
                        dir_root: canonical_dir.to_string_lossy().to_string(),
                        relative_path: "xss.svg".to_string(),
                        file_name: "xss.svg".to_string(),
                        ext: "svg".to_string(),
                        size: 27,
                        fingerprint: "test".to_string(),
                    },
                },
            );
            scopes.insert(
                scope.clone(),
                ScopedFsIndex {
                    authorized_dirs: vec![canonical_dir],
                    files_by_id,
                    ..Default::default()
                },
            );
        }

        let resp = serve_scoped_file(
            Method::GET,
            HeaderMap::new(),
            &scope,
            &file_id,
            &MEDIA_STATE.token,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
            "sandbox; default-src 'none'"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        MEDIA_STATE.scopes.write().remove(&scope);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_sensitive_authorized_dirs() {
        #[cfg(target_os = "windows")]
        assert!(validate_authorized_dir(Path::new(r"C:\")).is_err());
        #[cfg(not(target_os = "windows"))]
        assert!(validate_authorized_dir(Path::new("/")).is_err());

        assert!(validate_authorized_dir(Path::new(r"C:\Users\alice\.ssh")).is_err());
        assert!(validate_authorized_dir(Path::new(r"C:\Users\alice\.aws")).is_err());
        let vault_dir = get_app_data_dir().join("vault");
        assert!(validate_authorized_dir(&vault_dir).is_err());
    }

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-1023", 5000), Some((0, 1023)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-256", 1000), Some((744, 999)));
        assert_eq!(parse_byte_range("bytes=1000-1200", 1000), None);
        assert_eq!(parse_byte_range("bytes=500-200", 1000), None);
    }

    #[test]
    fn infers_extended_mime_types() {
        assert_eq!(guess_file_mime(Path::new("a.flac")), "audio/flac");
        assert_eq!(guess_file_mime(Path::new("bg.webm")), "video/webm");
        assert_eq!(guess_file_mime(Path::new("cover.webp")), "image/webp");
        assert_eq!(
            guess_file_mime(Path::new("lut.cube")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            guess_file_mime(Path::new("raw.bin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn roundtrips_base64_and_scope_validation() {
        let sample = b"hello vtsuru \x00\xff!";
        let encoded = encode_base64(sample);
        assert_eq!(decode_base64(&encoded).unwrap(), sample);
        assert!(normalize_scope("music").is_ok());
        assert!(normalize_scope("sfx_pack-1").is_ok());
        assert!(normalize_scope("../etc").is_err());
    }
}
