use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
mod mixer;
#[cfg(windows)]
mod policy;
#[cfg(any(windows, test))]
mod wasapi;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: String,
    pub is_default_console: bool,
    pub is_default_communications: bool,
    pub muted: bool,
    pub volume: f32,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bits_per_sample: Option<u16>,
    pub vb_cable_kind: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSessionInfo {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    pub exe_path: Option<String>,
    pub window_title: Option<String>,
    pub obs_window_spec: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub state: String,
    pub peak: f32,
    pub is_system_sounds: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VbCableChannelStatus {
    pub kind: String,
    pub label: String,
    pub render_device_id: Option<String>,
    pub render_device_name: Option<String>,
    pub render_sample_rate: Option<u32>,
    pub render_muted: bool,
    pub render_volume: Option<f32>,
    pub capture_device_id: Option<String>,
    pub capture_device_name: Option<String>,
    pub capture_sample_rate: Option<u32>,
    pub capture_muted: bool,
    pub capture_volume: Option<f32>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VbCableIssue {
    pub code: String,
    pub severity: String,
    pub title: String,
    pub detail: String,
    pub can_auto_fix: bool,
    pub device_id: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VbCableDiagnostics {
    pub installed: bool,
    pub channels: Vec<VbCableChannelStatus>,
    pub default_render_is_vb_cable: bool,
    pub default_render_device_id: Option<String>,
    pub default_render_device_name: Option<String>,
    pub recommended_physical_render_id: Option<String>,
    pub recommended_physical_render_name: Option<String>,
    pub default_capture_sample_rate: Option<u32>,
    pub issues: Vec<VbCableIssue>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioAppRouteItem {
    pub pid: u32,
    pub process_name: String,
    pub output_device_id: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioAppRoutesSnapshot {
    pub supported: bool,
    pub reason: Option<String>,
    pub routes: Vec<AudioAppRouteItem>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioAppRouteSetResult {
    pub applied: bool,
    pub fallback_opened_settings: bool,
    pub message: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioMixConfig {
    pub mic_device_id: Option<String>,
    pub mic_volume: f32,
    pub mic_muted: bool,
    pub app_pids: Vec<u32>,
    pub app_volume: f32,
    pub app_muted: bool,
    pub output_device_id: String,
    pub monitor_device_id: Option<String>,
    pub monitor_app_only: bool,
    pub monitor_volume: f32,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioMixStatus {
    pub running: bool,
    pub config: Option<AudioMixConfig>,
    pub mic_peak: f32,
    pub app_peak: f32,
    pub output_peak: f32,
    pub active_app_pids: Vec<u32>,
    pub output_sample_rate: Option<u32>,
    pub last_error: Option<String>,
}

#[cfg(windows)]
fn worker<T: Send + 'static>(
    job: impl FnOnce() -> windows::core::Result<T> + Send + 'static,
) -> Result<T, String> {
    std::thread::Builder::new()
        .name("audio-control".into())
        .spawn(move || {
            let _com = wasapi::Apartment::new()?;
            job()
        })
        .map_err(|err| err.to_string())?
        .join()
        .map_err(|_| "音频线程异常退出".to_string())?
        .map_err(|err| err.to_string())
}

#[tauri::command]
pub fn audio_list_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    #[cfg(windows)]
    {
        worker(wasapi::devices)
    }
    #[cfg(not(windows))]
    {
        let _ = ();
        Ok(vec![])
    }
}

#[tauri::command]
pub fn audio_list_sessions() -> Result<Vec<AudioSessionInfo>, String> {
    #[cfg(windows)]
    {
        worker(wasapi::sessions)
    }
    #[cfg(not(windows))]
    {
        let _ = ();
        Ok(vec![])
    }
}

#[tauri::command]
pub fn audio_set_session_volume(pid: u32, volume: f32) -> Result<(), String> {
    #[cfg(windows)]
    {
        worker(move || wasapi::change_sessions(pid, Some(volume.clamp(0., 1.)), None))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, volume);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_set_session_mute(pid: u32, muted: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        worker(move || wasapi::change_sessions(pid, None, Some(muted)))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, muted);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_set_device_volume(device_id: String, volume: f32) -> Result<(), String> {
    #[cfg(windows)]
    {
        worker(move || wasapi::change_device(&device_id, Some(volume.clamp(0., 1.)), None))
    }
    #[cfg(not(windows))]
    {
        let _ = (device_id, volume);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_set_device_mute(device_id: String, muted: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        worker(move || wasapi::change_device(&device_id, None, Some(muted)))
    }
    #[cfg(not(windows))]
    {
        let _ = (device_id, muted);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_set_default_device(device_id: String, role: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        worker(move || policy::default_device(&device_id, &role))
    }
    #[cfg(not(windows))]
    {
        let _ = (device_id, role);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_get_vbcable_diagnostics() -> Result<VbCableDiagnostics, String> {
    #[cfg(windows)]
    {
        worker(wasapi::devices).map(wasapi::diagnose)
    }
    #[cfg(not(windows))]
    {
        let _ = ();
        Ok(Default::default())
    }
}

#[tauri::command]
pub fn audio_get_app_routes() -> Result<AudioAppRoutesSnapshot, String> {
    #[cfg(windows)]
    {
        worker(policy::routes)
    }
    #[cfg(not(windows))]
    {
        let _ = ();
        Ok(AudioAppRoutesSnapshot {
            reason: Some("仅支持 Windows".into()),
            ..Default::default()
        })
    }
}

#[tauri::command]
pub fn audio_set_app_output(
    pid: u32,
    device_id: Option<String>,
) -> Result<AudioAppRouteSetResult, String> {
    #[cfg(windows)]
    {
        worker(move || policy::set_route(pid, device_id))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, device_id);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_open_system_sound_settings(page: Option<String>) -> Result<(), String> {
    #[cfg(windows)]
    {
        policy::settings(page.as_deref())
    }
    #[cfg(not(windows))]
    {
        let _ = (page);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_mix_start(
    app: tauri::AppHandle,
    config: AudioMixConfig,
) -> Result<AudioMixStatus, String> {
    #[cfg(windows)]
    {
        mixer::configure(app, config, false)
    }
    #[cfg(not(windows))]
    {
        let _ = (app, config);
        Err("仅支持 Windows".into())
    }
}

#[tauri::command]
pub fn audio_mix_update(
    app: tauri::AppHandle,
    config: AudioMixConfig,
) -> Result<AudioMixStatus, String> {
    #[cfg(windows)]
    {
        mixer::configure(app, config, true)
    }
    #[cfg(not(windows))]
    {
        let _ = (app, config);
        Err("仅支持 Windows".into())
    }
}

#[cfg(windows)]
static ENGINE: parking_lot::Mutex<Option<mixer::Engine>> = parking_lot::Mutex::new(None);

pub fn stop_mixer_sync() {
    #[cfg(windows)]
    if let Some(engine) = ENGINE.lock().take() {
        engine.stop();
    }
}

#[tauri::command]
pub fn audio_mix_stop() -> Result<AudioMixStatus, String> {
    stop_mixer_sync();
    Ok(AudioMixStatus::default())
}
#[tauri::command]
pub fn audio_mix_status() -> Result<AudioMixStatus, String> {
    #[cfg(windows)]
    if let Some(engine) = ENGINE.lock().as_ref() {
        return Ok(engine.status());
    }
    Ok(AudioMixStatus::default())
}
