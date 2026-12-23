use crate::ffmpeg_install::FFMPEG_INSTALL;
use crate::rpc_server::RPC_PORT;
use lazy_static::lazy_static;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{sleep, Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const COMPLETED_JOB_RETENTION_SECONDS: i64 = 5 * 60;

lazy_static! {
    pub static ref FFMPEG_JOBS: FfmpegJobManager = FfmpegJobManager::new();
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PipeMode {
    Null,
    Pipe,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnFfmpegJobRequest {
    pub label: Option<String>,
    pub args: Vec<String>,
    pub stdin: PipeMode,
    pub stdout: PipeMode,
    pub stderr: PipeMode,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FfmpegJobState {
    Running,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegJobStatus {
    pub id: String,
    pub label: Option<String>,
    pub state: FfmpegJobState,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnFfmpegJobResponse {
    pub job: FfmpegJobStatus,
    pub token: String,
    pub ws_base_url: String,
    pub has_stdin: bool,
    pub has_stdout: bool,
    pub has_stderr: bool,
}

struct FfmpegJob {
    token: String,
    status: Arc<RwLock<FfmpegJobStatus>>,
    cancel: CancellationToken,
    stdin: Option<mpsc::Sender<Vec<u8>>>,
    stdout: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    stderr: Mutex<Option<mpsc::Receiver<String>>>,
}

pub struct FfmpegJobManager {
    jobs: RwLock<HashMap<String, Arc<FfmpegJob>>>,
}

impl FfmpegJobManager {
    fn new() -> Self {
        Self {
            jobs: RwLock::new(HashMap::new()),
        }
    }

    pub async fn spawn(
        &self,
        request: SpawnFfmpegJobRequest,
    ) -> Result<SpawnFfmpegJobResponse, String> {
        if request.args.is_empty() {
            return Err("FFmpeg 参数不能为空".to_string());
        }
        if request.args.iter().any(|arg| arg.contains('\0')) {
            return Err("FFmpeg 参数包含空字符".to_string());
        }

        self.prune_expired(chrono::Utc::now().timestamp());

        let stdin_mode = request.stdin;
        let stdout_mode = request.stdout;
        let stderr_mode = request.stderr;
        let mut command = create_command(&request.args, stdin_mode, stdout_mode, stderr_mode)?;
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动 FFmpeg 失败: {error}"))?;

        let id = Uuid::new_v4().to_string();
        let token = Uuid::new_v4().to_string();
        let status = Arc::new(RwLock::new(FfmpegJobStatus {
            id: id.clone(),
            label: request.label,
            state: FfmpegJobState::Running,
            started_at: chrono::Utc::now().timestamp(),
            ended_at: None,
            exit_code: None,
            message: None,
        }));
        let cancel = CancellationToken::new();

        let stdin = child
            .stdin
            .take()
            .map(|pipe| pipe_stdin(pipe, cancel.clone()));
        let stdout = child.stdout.take().map(|pipe| {
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(read_binary_stream(pipe, tx));
            rx
        });
        let last_stderr = Arc::new(RwLock::new(None));
        let stderr = child.stderr.take().map(|pipe| {
            let (tx, rx) = mpsc::channel(256);
            tokio::spawn(read_text_stream(pipe, tx, last_stderr.clone()));
            rx
        });

        let job = Arc::new(FfmpegJob {
            token: token.clone(),
            status: status.clone(),
            cancel: cancel.clone(),
            stdin,
            stdout: Mutex::new(stdout),
            stderr: Mutex::new(stderr),
        });
        self.jobs.write().insert(id.clone(), job);

        tokio::spawn(monitor_child(child, cancel, status.clone(), last_stderr));

        let job_status = status.read().clone();
        Ok(SpawnFfmpegJobResponse {
            job: job_status,
            token,
            ws_base_url: format!("ws://127.0.0.1:{RPC_PORT}/media/jobs/{id}"),
            has_stdin: stdin_mode == PipeMode::Pipe,
            has_stdout: stdout_mode == PipeMode::Pipe,
            has_stderr: stderr_mode == PipeMode::Pipe,
        })
    }

    pub async fn stop(&self, id: &str) -> Result<FfmpegJobStatus, String> {
        let job = self.job(id)?;
        job.cancel.cancel();
        for _ in 0..200 {
            let status = job.status.read().clone();
            if status.state != FfmpegJobState::Running {
                return Ok(status);
            }
            sleep(Duration::from_millis(50)).await;
        }
        Err("等待 FFmpeg 停止超时".to_string())
    }

    pub fn get(&self, id: &str) -> Result<FfmpegJobStatus, String> {
        Ok(self.job(id)?.status.read().clone())
    }

    pub fn list(&self) -> Vec<FfmpegJobStatus> {
        self.jobs
            .read()
            .values()
            .map(|job| job.status.read().clone())
            .collect()
    }

    pub async fn stop_all(&self) {
        let ids = self.jobs.read().keys().cloned().collect::<Vec<_>>();
        for id in ids {
            let _ = self.stop(&id).await;
        }
    }

    pub fn stdin(&self, id: &str, token: &str) -> Result<mpsc::Sender<Vec<u8>>, String> {
        self.authorized_job(id, token)?
            .stdin
            .clone()
            .ok_or_else(|| "此 FFmpeg 任务未启用 stdin 管道".to_string())
    }

    pub fn take_stdout(&self, id: &str, token: &str) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        self.authorized_job(id, token)?
            .stdout
            .lock()
            .take()
            .ok_or_else(|| "FFmpeg stdout 管道不存在或已被连接".to_string())
    }

    pub fn take_stderr(&self, id: &str, token: &str) -> Result<mpsc::Receiver<String>, String> {
        self.authorized_job(id, token)?
            .stderr
            .lock()
            .take()
            .ok_or_else(|| "FFmpeg stderr 管道不存在或已被连接".to_string())
    }

    fn prune_expired(&self, now: i64) {
        // A later invocation can still be polling status or attaching to a finished job's pipe.
        let cutoff = now - COMPLETED_JOB_RETENTION_SECONDS;
        self.jobs
            .write()
            .retain(|_, job| job.status.read().ended_at.is_none_or(|end| end > cutoff));
    }

    fn job(&self, id: &str) -> Result<Arc<FfmpegJob>, String> {
        self.jobs
            .read()
            .get(id)
            .cloned()
            .ok_or_else(|| "FFmpeg 任务不存在".to_string())
    }

    fn authorized_job(&self, id: &str, token: &str) -> Result<Arc<FfmpegJob>, String> {
        let job = self.job(id)?;
        if !constant_time_eq(&job.token, token) {
            return Err("FFmpeg 任务凭据无效".to_string());
        }
        Ok(job)
    }
}

/// 常量时间字符串比对，避免凭据校验产生时序侧信道
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let max_len = ab.len().max(bb.len());
    let mut diff = ab.len() ^ bb.len();
    for i in 0..max_len {
        let x = ab.get(i).copied().unwrap_or(0);
        let y = bb.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

fn pipe_stdin(
    mut pipe: tokio::process::ChildStdin,
    cancel: CancellationToken,
) -> mpsc::Sender<Vec<u8>> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                chunk = rx.recv() => {
                    let Some(chunk) = chunk else { break };
                    if pipe.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    tx
}

async fn monitor_child(
    mut child: tokio::process::Child,
    cancel: CancellationToken,
    status: Arc<RwLock<FfmpegJobStatus>>,
    last_stderr: Arc<RwLock<Option<String>>>,
) {
    let (result, stopped) = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            (child.wait().await, true)
        }
        result = child.wait() => (result, false),
    };
    cancel.cancel();
    finish_status(&status, result, stopped, &last_stderr);
}

fn create_command(
    args: &[String],
    stdin: PipeMode,
    stdout: PipeMode,
    stderr: PipeMode,
) -> Result<Command, String> {
    let (executable, _) = FFMPEG_INSTALL.resolve_executable()?;

    let mut command = Command::new(executable);
    command.args(args).kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.stdin(stdio(stdin));
    command.stdout(stdio(stdout));
    command.stderr(stdio(stderr));
    Ok(command)
}

fn stdio(mode: PipeMode) -> Stdio {
    match mode {
        PipeMode::Null => Stdio::null(),
        PipeMode::Pipe => Stdio::piped(),
    }
}

async fn read_binary_stream(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let Ok(size) = stream.read(&mut buffer).await else {
            return;
        };
        if size == 0 || tx.send(buffer[..size].to_vec()).await.is_err() {
            return;
        }
    }
}

async fn read_text_stream(
    stream: impl tokio::io::AsyncRead + Unpin,
    tx: mpsc::Sender<String>,
    last_line: Arc<RwLock<Option<String>>>,
) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        *last_line.write() = Some(line.clone());
        let _ = tx.try_send(line);
    }
}

fn finish_status(
    status: &Arc<RwLock<FfmpegJobStatus>>,
    result: std::io::Result<std::process::ExitStatus>,
    stopped: bool,
    last_stderr: &Arc<RwLock<Option<String>>>,
) {
    let mut status = status.write();
    status.ended_at = Some(chrono::Utc::now().timestamp());
    match result {
        Ok(exit) => {
            status.exit_code = exit.code();
            status.state = if stopped || exit.success() {
                FfmpegJobState::Stopped
            } else {
                FfmpegJobState::Failed
            };
            if status.state == FfmpegJobState::Failed {
                status.message = last_stderr.read().clone();
            }
        }
        Err(error) => {
            status.state = FfmpegJobState::Failed;
            status.message = Some(format!("等待 FFmpeg 退出失败: {error}"));
        }
    }
}

#[tauri::command]
pub async fn spawn_ffmpeg_job(
    request: SpawnFfmpegJobRequest,
) -> Result<SpawnFfmpegJobResponse, String> {
    FFMPEG_JOBS.spawn(request).await
}

#[tauri::command]
pub async fn stop_ffmpeg_job(id: String) -> Result<FfmpegJobStatus, String> {
    FFMPEG_JOBS.stop(&id).await
}

#[tauri::command]
pub fn get_ffmpeg_job(id: String) -> Result<FfmpegJobStatus, String> {
    FFMPEG_JOBS.get(&id)
}

#[tauri::command]
pub fn list_ffmpeg_jobs() -> Vec<FfmpegJobStatus> {
    FFMPEG_JOBS.list()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    fn tone_request(stdout: PipeMode) -> SpawnFfmpegJobRequest {
        SpawnFfmpegJobRequest {
            label: Some("native-media-test".into()),
            args: [
                "-hide_banner",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=16000",
                "-t",
                "0.5",
                "-ac",
                "1",
                "-f",
                "s16le",
                "pipe:1",
            ]
            .map(str::to_owned)
            .to_vec(),
            stdin: PipeMode::Null,
            stdout,
            stderr: PipeMode::Pipe,
        }
    }

    #[tokio::test]
    #[ignore = "requires a local FFmpeg installation"]
    async fn completed_job_retains_status_and_output_when_another_job_starts() {
        let manager = FfmpegJobManager::new();
        let first = manager.spawn(tone_request(PipeMode::Pipe)).await.unwrap();
        timeout(Duration::from_secs(10), async {
            while manager.get(&first.job.id).unwrap().state == FfmpegJobState::Running {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("FFmpeg tone generation should finish");
        let second = manager.spawn(tone_request(PipeMode::Null)).await.unwrap();
        let status = manager.get(&first.job.id).unwrap();
        assert_eq!(status.exit_code, Some(0));
        let mut output = manager.take_stdout(&first.job.id, &first.token).unwrap();
        let samples = timeout(Duration::from_secs(10), async {
            let mut samples = Vec::new();
            while let Some(chunk) = output.recv().await {
                samples.extend(chunk);
            }
            samples
        })
        .await
        .expect("FFmpeg stdout should reach EOF");
        assert_eq!(samples.len(), 16_000);
        assert!(samples.iter().any(|sample| *sample != 0));
        manager.stop(&second.job.id).await.unwrap();
        manager.prune_expired(status.ended_at.unwrap() + COMPLETED_JOB_RETENTION_SECONDS);
        assert!(manager.get(&first.job.id).is_err());
    }

    #[test]
    fn constant_time_eq_compares_accurately() {
        assert!(constant_time_eq("abc-123", "abc-123"));
        assert!(constant_time_eq("", ""));
        assert!(!constant_time_eq("abc-123", "abc-124"));
        assert!(!constant_time_eq("abc-123", "abc-12"));
        assert!(!constant_time_eq("abc", "abcdef"));
    }
}
