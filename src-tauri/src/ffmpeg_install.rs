use crate::ffmpeg_jobs::constant_time_eq;
use crate::paths::get_ffmpeg_local_path;
use futures::StreamExt;
use lazy_static::lazy_static;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const FFMPEG_DOWNLOAD_URL: &str = "https://files.vtsuru.suki.club/things/ffmpeg.exe";
const FFMPEG_SHA256_URL: &str = "https://files.vtsuru.suki.club/things/ffmpeg.exe.sha256";
const FFMPEG_ALLOWED_HOST: &str = "files.vtsuru.suki.club";
/// 可选内置固定 SHA-256（小写 64 位 hex），发布锁死版本时填入即可强制校验
const FFMPEG_PINNED_SHA256: Option<&str> = None;
const FFMPEG_MIN_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegStatus {
    pub available: bool,
    pub path: Option<String>,
    pub source: String, // "custom" | "local" | "system" | "none"
    pub version: Option<String>,
    pub custom_path: Option<String>,
    pub can_auto_download: bool,
    pub downloading: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegDownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub percent: Option<f64>,
}

pub struct FfmpegInstallManager {
    custom_path: RwLock<Option<PathBuf>>,
    downloading: AtomicBool,
}

lazy_static! {
    pub static ref FFMPEG_INSTALL: FfmpegInstallManager = FfmpegInstallManager::new();
}

impl FfmpegInstallManager {
    fn new() -> Self {
        Self {
            custom_path: RwLock::new(None),
            downloading: AtomicBool::new(false),
        }
    }

    pub fn set_custom_path(&self, path: Option<String>) -> Result<FfmpegStatus, String> {
        let trimmed = path
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());

        if let Some(ref p) = trimmed {
            let canonical = validate_custom_ffmpeg_path(Path::new(p))?;
            probe_ffmpeg_version(&canonical.to_string_lossy())
                .map_err(|e| format!("指定的路径不是有效的 FFmpeg 可执行文件: {e}"))?;
            *self.custom_path.write() = Some(canonical);
        } else {
            *self.custom_path.write() = None;
        }

        Ok(self.get_status())
    }

    /// 按优先级解析可用 FFmpeg 可执行路径: 自定义路径 > 内置路径 > 系统 PATH
    pub fn resolve_executable(&self) -> Result<(String, &'static str), String> {
        if let Some(custom) = self.custom_path.read().clone() {
            if let Ok(validated) = validate_custom_ffmpeg_path(&custom) {
                return Ok((validated.to_string_lossy().into_owned(), "custom"));
            }
        }

        let local = get_ffmpeg_local_path();
        if local.exists() {
            return Ok((local.to_string_lossy().into_owned(), "local"));
        }

        if probe_ffmpeg_version("ffmpeg").is_ok() {
            return Ok(("ffmpeg".to_string(), "system"));
        }

        Err("未找到 FFmpeg，请在客户端内下载或指定本地 FFmpeg 路径".to_string())
    }

    pub fn get_status(&self) -> FfmpegStatus {
        let custom_path = self
            .custom_path
            .read()
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let downloading = self.downloading.load(Ordering::SeqCst);
        let can_auto_download = cfg!(target_os = "windows");

        match self.resolve_executable() {
            Ok((exe, source)) => {
                let version = probe_ffmpeg_version(&exe).ok();
                FfmpegStatus {
                    available: version.is_some(),
                    path: Some(exe),
                    source: source.to_string(),
                    version,
                    custom_path,
                    can_auto_download,
                    downloading,
                }
            }
            Err(_) => FfmpegStatus {
                available: false,
                path: None,
                source: "none".to_string(),
                version: None,
                custom_path,
                can_auto_download,
                downloading,
            },
        }
    }

    pub async fn download(&self, app: AppHandle) -> Result<FfmpegStatus, String> {
        if !cfg!(target_os = "windows") {
            return Err("当前平台暂不支持自动下载 FFmpeg，请通过系统包管理器安装（如 brew/apt install ffmpeg）或手动指定路径".to_string());
        }

        if self
            .downloading
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("FFmpeg 正在下载中，请勿重复操作".to_string());
        }

        struct ResetGuard<'a>(&'a AtomicBool);
        impl Drop for ResetGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _guard = ResetGuard(&self.downloading);

        let target_path = get_ffmpeg_local_path();
        if let Some(parent) = target_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建 FFmpeg 目录失败: {e}"))?;
        }

        let tmp_path = target_path.with_extension(format!("exe.{}.download", Uuid::new_v4().simple()));
        let _ = tokio::fs::remove_file(&tmp_path).await;

        log::info!(
            "[FFmpeg] 开始从 {} 下载至 {}",
            FFMPEG_DOWNLOAD_URL,
            target_path.to_string_lossy()
        );

        let client = build_ffmpeg_download_client()?;
        let response = client
            .get(FFMPEG_DOWNLOAD_URL)
            .send()
            .await
            .map_err(|e| format!("请求 FFmpeg 下载失败: {e}"))?;

        if !response.status().is_success() {
            return Err(format!("下载 FFmpeg 失败: HTTP {}", response.status()));
        }

        let total = response.content_length();
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|e| format!("创建临时文件失败: {e}"))?;

        let mut downloaded: u64 = 0;
        let mut last_emitted_pct: i64 = -1;
        let mut hasher = Sha256::new();
        let mut stream = response.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(format!("下载 FFmpeg 数据流中断: {e}"));
                }
            };
            if let Err(e) = file.write_all(&chunk).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(format!("写入临时文件失败: {e}"));
            }
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;

            let percent = total.filter(|&t| t > 0).map(|t| (downloaded as f64 / t as f64) * 100.0);
            let bucket = percent.map(|p| p.floor() as i64).unwrap_or(-1);
            if bucket != last_emitted_pct || total.is_none() {
                last_emitted_pct = bucket;
                let _ = app.emit(
                    "ffmpeg://download-progress",
                    FfmpegDownloadProgress {
                        downloaded,
                        total,
                        percent,
                    },
                );
            }
        }

        if let Err(e) = file.flush().await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("刷新文件缓存失败: {e}"));
        }
        drop(file);

        // 执行前先做体积、PE 文件头与 SHA-256 完整性校验，禁止直接运行未经验证的下载文件
        if downloaded < FFMPEG_MIN_BYTES {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!(
                "下载的 FFmpeg 文件体积异常 ({downloaded} bytes)"
            ));
        }
        if let Err(e) = verify_pe_header(&tmp_path) {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("下载的 FFmpeg 文件头校验失败: {e}"));
        }
        let actual_sha256 = hex::encode(hasher.finalize());
        if let Err(e) = verify_downloaded_sha256(&client, &actual_sha256).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("下载的 FFmpeg 完整性校验失败: {e}"));
        }

        // 验证下载的二进制可执行
        if let Err(e) = verify_executable(&tmp_path) {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("下载的 FFmpeg 校验失败: {e}"));
        }

        if target_path.exists() {
            let _ = tokio::fs::remove_file(&target_path).await;
        }
        tokio::fs::rename(&tmp_path, &target_path)
            .await
            .map_err(|e| format!("替换 FFmpeg 文件失败: {e}"))?;

        log::info!("[FFmpeg] 下载并校验完成: {}", target_path.to_string_lossy());
        Ok(self.get_status())
    }
}

fn is_allowed_ffmpeg_filename_for_os(path: &Path, is_windows: bool) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if is_windows {
        name.eq_ignore_ascii_case("ffmpeg.exe")
    } else {
        name == "ffmpeg"
    }
}

pub(crate) fn validate_custom_ffmpeg_path(path: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|_| format!("指定的 FFmpeg 文件不存在: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err("不允许将符号链接作为自定义 FFmpeg 路径".to_string());
    }
    if !meta.file_type().is_file() {
        return Err("指定的 FFmpeg 路径不是常规文件".to_string());
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("无法规范化 FFmpeg 路径: {e}"))?;
    if !canonical.is_file() {
        return Err("指定的 FFmpeg 路径不是有效文件".to_string());
    }
    if !is_allowed_ffmpeg_filename_for_os(&canonical, cfg!(target_os = "windows")) {
        let expected = if cfg!(target_os = "windows") {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        return Err(format!("自定义 FFmpeg 文件名必须为 {expected}"));
    }
    Ok(canonical)
}

fn build_ffmpeg_download_client() -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("FFmpeg 下载重定向次数过多");
        }
        let url = attempt.url();
        if url.scheme() != "https" {
            return attempt.error("FFmpeg 下载拒绝非 HTTPS 重定向");
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if host != FFMPEG_ALLOWED_HOST {
            return attempt.error("FFmpeg 下载拒绝跨域重定向");
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .https_only(true)
        .redirect(policy)
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("构建 FFmpeg 下载客户端失败: {e}"))
}

fn verify_pe_header(path: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| format!("读取文件头失败: {e}"))?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic)
        .map_err(|e| format!("文件过小或无法读取魔数: {e}"))?;
    if &magic != b"MZ" {
        return Err("不是有效的 Windows PE 可执行文件 (缺少 MZ 文件头)".to_string());
    }
    Ok(())
}

fn parse_sha256_manifest(text: &str) -> Result<String, String> {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .ok_or_else(|| "SHA-256 清单为空".to_string())?;
    let digest = first
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("SHA-256 清单格式无效".to_string());
    }
    Ok(digest)
}

async fn verify_downloaded_sha256(client: &reqwest::Client, actual_hex: &str) -> Result<(), String> {
    let actual_lower = actual_hex.to_ascii_lowercase();
    if let Some(pinned) = FFMPEG_PINNED_SHA256 {
        let expected = pinned.trim().to_ascii_lowercase();
        if !constant_time_eq(&actual_lower, &expected) {
            return Err("SHA-256 与内置固定哈希不匹配".to_string());
        }
        return Ok(());
    }

    let resp = client
        .get(FFMPEG_SHA256_URL)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("拉取同源 SHA-256 清单失败: {e}"))?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        log::warn!(
            "[FFmpeg] 远端暂未提供 {FFMPEG_SHA256_URL}，当前仅通过 HTTPS 同源、体积与 PE 文件头校验 (sha256={actual_lower})"
        );
        return Ok(());
    }
    if !resp.status().is_success() {
        return Err(format!("拉取 SHA-256 清单返回 HTTP {}", resp.status()));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("读取 SHA-256 清单失败: {e}"))?;
    let expected = parse_sha256_manifest(&body)?;
    if !constant_time_eq(&actual_lower, &expected) {
        return Err(format!(
            "SHA-256 不匹配 (expected={expected}, actual={actual_lower})"
        ));
    }
    Ok(())
}

fn verify_executable(path: &Path) -> Result<String, String> {
    probe_ffmpeg_version(&path.to_string_lossy())
}

fn probe_ffmpeg_version(exe: &str) -> Result<String, String> {
    let mut cmd = Command::new(exe);
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("无法执行 {exe}: {e}"))?;

    if !output.status.success() {
        return Err(format!("退出码异常: {:?}", output.status.code()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim().to_string();
    if first_line.is_empty() {
        Err("输出为空".to_string())
    } else {
        Ok(first_line)
    }
}

#[tauri::command]
pub fn get_ffmpeg_status() -> FfmpegStatus {
    FFMPEG_INSTALL.get_status()
}

#[tauri::command]
pub fn set_custom_ffmpeg_path(path: Option<String>) -> Result<FfmpegStatus, String> {
    FFMPEG_INSTALL.set_custom_path(path)
}

#[tauri::command]
pub async fn download_ffmpeg(app: AppHandle) -> Result<FfmpegStatus, String> {
    FFMPEG_INSTALL.download(app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_ffmpeg_custom_paths() {
        let dir = std::env::temp_dir().join(format!("vtsuru_ffmpeg_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("calc.exe");
        std::fs::write(&bad, b"MZfake").unwrap();

        let err = FFMPEG_INSTALL.set_custom_path(Some(bad.to_string_lossy().into_owned()));
        assert!(err.is_err());

        let bat = dir.join("ffmpeg.bat");
        std::fs::write(&bat, b"@echo off").unwrap();
        assert!(validate_custom_ffmpeg_path(&bat).is_err());

        assert!(is_allowed_ffmpeg_filename_for_os(
            Path::new("C:/tools/FFMPEG.EXE"),
            true
        ));
        assert!(!is_allowed_ffmpeg_filename_for_os(
            Path::new("C:/tools/ffmpeg.exe.bat"),
            true
        ));
        assert!(is_allowed_ffmpeg_filename_for_os(
            Path::new("/usr/bin/ffmpeg"),
            false
        ));
        assert!(!is_allowed_ffmpeg_filename_for_os(
            Path::new("/usr/bin/ffmpeg.sh"),
            false
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_sha256_manifest_and_pe_magic() {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_sha256_manifest(&format!("{digest}  ffmpeg.exe\n")).unwrap(),
            digest
        );
        assert_eq!(
            parse_sha256_manifest(&digest.to_ascii_uppercase()).unwrap(),
            digest
        );
        assert!(parse_sha256_manifest("not-a-hash").is_err());

        let dir = std::env::temp_dir().join(format!("vtsuru_pe_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.exe");
        std::fs::write(&good, b"MZ\x90\x00").unwrap();
        assert!(verify_pe_header(&good).is_ok());

        let bad = dir.join("bad.exe");
        std::fs::write(&bad, b"<!DOCTYPE html>").unwrap();
        assert!(verify_pe_header(&bad).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
