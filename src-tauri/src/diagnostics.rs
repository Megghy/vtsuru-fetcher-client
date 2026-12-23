use crate::ffmpeg_install::{FfmpegStatus, FFMPEG_INSTALL};
use crate::ffmpeg_jobs::FFMPEG_JOBS;
use crate::heartbeat::{HeartbeatStatus, HEARTBEAT_MONITOR};
use crate::paths::get_log_dir;
use crate::rpc_server::{RpcServerStatus, RPC_SERVER};
use serde::Serialize;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::time::UNIX_EPOCH;
use sysinfo::System;
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFileMeta {
    pub name: String,
    pub size_bytes: u64,
    pub modified_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticLogFile {
    pub name: String,
    pub truncated: bool,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub autostart_launch: bool,
    pub log_dir: String,
    pub log_files: Vec<LogFileMeta>,
    pub rpc: RpcServerStatus,
    pub heartbeat: HeartbeatStatus,
    pub ffmpeg: FfmpegStatus,
    pub active_ffmpeg_jobs: usize,
    pub memory_total: u64,
    pub memory_free: u64,
}

pub fn is_autostart_arg_present() -> bool {
    std::env::args().any(|arg| arg == "--autostart")
}

const REDACT_OVERLAP_BYTES: usize = 512;
const REDACTED: &str = "[REDACTED]";

fn is_key_boundary(byte: u8) -> bool {
    !(byte.is_ascii_alphanumeric() || byte == b'_')
}

fn find_header_value_start(lower_line: &str, key: &str) -> Option<usize> {
    let bytes = lower_line.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower_line[from..].find(key) {
        let pos = from + rel;
        let left_ok = pos == 0 || is_key_boundary(bytes[pos - 1]);
        let after_key = pos + key.len();
        if left_ok && after_key < bytes.len() && bytes[after_key] == b':' {
            let mut val_start = after_key + 1;
            while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                val_start += 1;
            }
            return Some(val_start);
        }
        from = pos + 1;
    }
    None
}

fn redact_headers_in_line(line: &mut String) {
    let lower = line.to_ascii_lowercase();
    if let Some(val_start) = find_header_value_start(&lower, "authorization") {
        let val = &line[val_start..];
        let trimmed = val.trim_end();
        if !trimmed.is_empty() {
            // 保留认证方案前缀（如 Bearer / Basic），脱敏凭据主体
            let redact_start = if let Some(sp) = trimmed.find(|c: char| c == ' ' || c == '\t') {
                let mut idx = val_start + sp;
                while idx < line.len() && matches!(line.as_bytes()[idx], b' ' | b'\t') {
                    idx += 1;
                }
                idx
            } else {
                val_start
            };
            if redact_start < line.len() {
                line.replace_range(redact_start..line.len(), REDACTED);
            }
        }
    }

    for key in ["set-cookie", "cookie"] {
        let lower = line.to_ascii_lowercase();
        if let Some(val_start) = find_header_value_start(&lower, key) {
            if val_start < line.len() {
                line.replace_range(val_start..line.len(), REDACTED);
            }
        }
    }
}

fn redact_json_fields_in_line(line: &mut String, keys: &[&str]) {
    for key in keys {
        let needle = format!("\"{key}\"");
        let mut from = 0;
        loop {
            let lower = line.to_ascii_lowercase();
            if from >= lower.len() {
                break;
            }
            let Some(rel) = lower[from..].find(&needle) else {
                break;
            };
            let after_key = from + rel + needle.len();
            let bytes = line.as_bytes();
            let mut idx = after_key;
            while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
                idx += 1;
            }
            if idx >= bytes.len() || bytes[idx] != b':' {
                from = after_key;
                continue;
            }
            idx += 1;
            while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
                idx += 1;
            }
            if idx >= bytes.len() || bytes[idx] != b'"' {
                from = idx;
                continue;
            }
            let val_start = idx + 1;
            let mut val_end = val_start;
            while val_end < bytes.len() {
                if bytes[val_end] == b'\\' && val_end + 1 < bytes.len() {
                    val_end += 2;
                    continue;
                }
                if bytes[val_end] == b'"' {
                    break;
                }
                val_end += 1;
            }
            line.replace_range(val_start..val_end, REDACTED);
            from = val_start + REDACTED.len();
        }
    }
}

fn redact_kv_fields_in_line(line: &mut String, keys: &[&str]) {
    for key in keys {
        let needle = format!("{key}=");
        let mut from = 0;
        loop {
            let lower = line.to_ascii_lowercase();
            if from >= lower.len() {
                break;
            }
            let Some(rel) = lower[from..].find(&needle) else {
                break;
            };
            let pos = from + rel;
            let left_ok = pos == 0 || is_key_boundary(lower.as_bytes()[pos - 1]);
            let val_start = pos + needle.len();
            if !left_ok {
                from = pos + 1;
                continue;
            }
            let val_end = line[val_start..]
                .find(|c: char| {
                    matches!(
                        c,
                        ';' | '&' | '"' | '\'' | ' ' | '\t' | '\r' | '\n' | ',' | '}' | ')' | ']' | '#'
                    )
                })
                .map(|offset| val_start + offset)
                .unwrap_or(line.len());
            line.replace_range(val_start..val_end, REDACTED);
            from = val_start + REDACTED.len();
        }
    }
}

/// 对日志中的常见敏感字段做大小写不敏感脱敏（Cookie、Token、Password、API Key、Secret、Authorization）
pub fn redact_sensitive_text(input: &str) -> String {
    const KV_KEYS: &[&str] = &[
        "sessdata",
        "bili_jct",
        "dedeuserid__ckmd5",
        "ac_time_value",
        "refresh_token",
        "access_token",
        "csrf_token",
        "token",
        "music_u",
        "__csrf",
        "serverpassword",
        "server_password",
        "password",
        "api_key",
        "secret",
    ];
    const JSON_KEYS: &[&str] = &[
        "sessdata",
        "bili_jct",
        "dedeuserid__ckmd5",
        "ac_time_value",
        "refresh_token",
        "access_token",
        "csrf_token",
        "token",
        "cookie",
        "music_u",
        "__csrf",
        "serverpassword",
        "server_password",
        "password",
        "api_key",
        "secret",
    ];

    let mut result = String::with_capacity(input.len());
    for line in input.lines() {
        let mut sanitized = line.to_string();
        redact_headers_in_line(&mut sanitized);
        redact_json_fields_in_line(&mut sanitized, JSON_KEYS);
        redact_kv_fields_in_line(&mut sanitized, KV_KEYS);
        result.push_str(&sanitized);
        result.push('\n');
    }
    result
}

fn trim_redacted_tail(content: String, limit: usize) -> String {
    if content.len() <= limit {
        return content;
    }
    let mut start = content.len() - limit;
    while start < content.len() && !content.is_char_boundary(start) {
        start += 1;
    }
    // 跳过截断处的半行，避免将残缺的敏感值片段暴露给前端
    if let Some(nl) = content[start..].find('\n') {
        start += nl + 1;
    }
    content[start..].to_string()
}

#[tauri::command]
pub fn get_diagnostics_info(app: AppHandle) -> DiagnosticsInfo {
    let log_dir = get_log_dir(Some(&app));
    let mut log_files = Vec::new();

    if let Ok(entries) = fs::read_dir(&log_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Ok(meta) = entry.metadata() {
                    let modified_at = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    log_files.push(LogFileMeta {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        size_bytes: meta.len(),
                        modified_at,
                    });
                }
            }
        }
    }
    log_files.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));

    let mut sys = System::new();
    sys.refresh_memory();

    DiagnosticsInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        autostart_launch: is_autostart_arg_present(),
        log_dir: log_dir.to_string_lossy().into_owned(),
        log_files,
        rpc: RPC_SERVER.get_status(),
        heartbeat: HEARTBEAT_MONITOR.get_status(),
        ffmpeg: FFMPEG_INSTALL.get_status(),
        active_ffmpeg_jobs: FFMPEG_JOBS.list().len(),
        memory_total: sys.total_memory(),
        memory_free: sys.free_memory(),
    }
}

#[tauri::command]
pub fn open_log_dir(app: AppHandle) -> Result<(), String> {
    let log_dir = get_log_dir(Some(&app));
    fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
    app.opener()
        .open_path(log_dir.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| format!("打开日志目录失败: {e}"))
}

#[tauri::command]
pub fn read_diagnostic_logs(
    app: AppHandle,
    max_bytes_per_file: Option<usize>,
) -> Result<Vec<DiagnosticLogFile>, String> {
    let limit = max_bytes_per_file.unwrap_or(512 * 1024).min(2 * 1024 * 1024);
    let log_dir = get_log_dir(Some(&app));
    if !log_dir.exists() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    let entries = fs::read_dir(&log_dir).map_err(|e| format!("读取日志目录失败: {e}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".log") {
            continue;
        }

        let Ok(mut file) = fs::File::open(&path) else {
            continue;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0) as usize;
        let truncated = len > limit;
        let read_window = if truncated {
            len.min(limit.saturating_add(REDACT_OVERLAP_BYTES))
        } else {
            len
        };
        if truncated && len > read_window {
            let _ = file.seek(SeekFrom::End(-(read_window as i64)));
        }
        let mut buf = Vec::with_capacity(read_window);
        if file.read_to_end(&mut buf).is_ok() {
            let raw = String::from_utf8_lossy(&buf);
            let redacted = redact_sensitive_text(&raw);
            let content = if truncated {
                trim_redacted_tail(redacted, limit)
            } else {
                redacted
            };
            results.push(DiagnosticLogFile {
                name,
                truncated,
                content,
            });
        }
    }

    results.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::{redact_sensitive_text, trim_redacted_tail};

    #[test]
    fn redacts_common_credentials() {
        let sample = "Cookie: SESSDATA=abc123; bili_jct=xyz789; foo=bar\n\
            Set-Cookie: MUSIC_U=mu_secret; __csrf=csrf_secret; Path=/\n\
            Authorization: Bearer secret.jwt.token\n\
            authorization: bearer lower_jwt_val\n\
            {\"token\" : \"t_12345\", \"access_token\": \"at_999\", \"serverPassword\" : \"obs_pwd\", \"server_password\":\"obs_pwd2\", \"api_key\": \"sk_live\", \"secret\": \"sec_1\"}\n\
            password=plain_pwd&csrf_token=csrf_q&MUSIC_U=mu_q&__csrf=c_q&token=tok_q&ok=yes";
        let out = redact_sensitive_text(sample);
        for leaked in [
            "abc123",
            "xyz789",
            "mu_secret",
            "csrf_secret",
            "secret.jwt.token",
            "lower_jwt_val",
            "t_12345",
            "at_999",
            "obs_pwd",
            "obs_pwd2",
            "sk_live",
            "sec_1",
            "plain_pwd",
            "csrf_q",
            "mu_q",
            "c_q",
            "tok_q",
        ] {
            assert!(!out.contains(leaked), "leaked secret: {leaked} in {out}");
        }
        assert!(out.contains("ok=yes"));
        assert!(out.contains("Cookie: [REDACTED]"));
        assert!(out.contains("Set-Cookie: [REDACTED]"));
        assert!(out.contains("Authorization: Bearer [REDACTED]"));
    }

    #[test]
    fn redacts_token_with_overlap_boundary() {
        let prefix = "x".repeat(40);
        let full = format!("{prefix}\ntoken=supersecretvalue\nnormal line\n");
        let redacted = redact_sensitive_text(&full);
        let trimmed = trim_redacted_tail(redacted, 28);
        assert!(!trimmed.contains("supersecretvalue"));
        assert!(trimmed.contains("normal line"));
    }
}
