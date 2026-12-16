use super::*;
#[cfg(windows)]
pub use native::*;
fn kind(name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    for letter in ["a", "b", "c", "d"] {
        if name.contains(&format!("cable-{letter}")) {
            return Some(letter.into());
        }
    }
    ["vb-audio virtual cable", "cable input", "cable output"]
        .iter()
        .any(|token| name.contains(token))
        .then(|| "standard".into())
}
fn spec(title: &str, class: &str, exe: &str) -> String {
    format!(
        "{}:{class}:{exe}",
        title.replace('#', "#23").replace(':', "#3A")
    )
}
fn issue(
    code: &str,
    title: &str,
    detail: String,
    device: Option<&AudioDeviceInfo>,
) -> VbCableIssue {
    VbCableIssue {
        code: code.into(),
        severity: if code == "not_installed" {
            "error"
        } else {
            "warning"
        }
        .into(),
        title: title.into(),
        detail,
        can_auto_fix: device.is_some(),
        device_id: device.map(|item| item.id.clone()),
    }
}
pub fn diagnose(devices: Vec<AudioDeviceInfo>) -> VbCableDiagnostics {
    let default = devices
        .iter()
        .find(|item| item.flow == "render" && item.is_default_console);
    let physical = devices
        .iter()
        .filter(|item| item.flow == "render" && item.vb_cable_kind.is_none())
        .max_by_key(|item| {
            (
                item.is_default_console,
                item.is_default_communications,
                !item.muted,
            )
        });
    let mut report = VbCableDiagnostics {
        default_render_is_vb_cable: default.is_some_and(|item| item.vb_cable_kind.is_some()),
        default_render_device_id: default.map(|item| item.id.clone()),
        default_render_device_name: default.map(|item| item.name.clone()),
        recommended_physical_render_id: physical.map(|item| item.id.clone()),
        recommended_physical_render_name: physical.map(|item| item.name.clone()),
        default_capture_sample_rate: devices
            .iter()
            .find(|item| item.flow == "capture" && item.is_default_console)
            .and_then(|item| item.sample_rate),
        ..Default::default()
    };
    if report.default_render_is_vb_cable {
        report.issues.push(issue(
            "default_render_hijacked",
            "默认播放设备为虚拟声卡",
            "将默认输出切换到扬声器或耳机".into(),
            physical,
        ));
    }
    for key in ["standard", "a", "b", "c", "d"] {
        let endpoint = |flow: &str| {
            devices
                .iter()
                .find(|item| item.vb_cable_kind.as_deref() == Some(key) && item.flow == flow)
        };
        let render = endpoint("render");
        let capture = endpoint("capture");
        if render.is_none() && capture.is_none() {
            continue;
        }
        let label = if key == "standard" {
            "VB-CABLE".into()
        } else {
            format!("VB-CABLE-{}", key.to_uppercase())
        };
        let channel = VbCableChannelStatus {
            kind: key.into(),
            label: label.clone(),
            render_device_id: render.map(|item| item.id.clone()),
            render_device_name: render.map(|item| item.name.clone()),
            render_sample_rate: render.and_then(|item| item.sample_rate),
            render_muted: render.is_some_and(|item| item.muted),
            render_volume: render.map(|item| item.volume),
            capture_device_id: capture.map(|item| item.id.clone()),
            capture_device_name: capture.map(|item| item.name.clone()),
            capture_sample_rate: capture.and_then(|item| item.sample_rate),
            capture_muted: capture.is_some_and(|item| item.muted),
            capture_volume: capture.map(|item| item.volume),
        };
        if matches!((channel.render_sample_rate,channel.capture_sample_rate),(Some(left),Some(right)) if left!=right)
        {
            report.issues.push(issue(
                "sample_rate_mismatch",
                "采样率不一致",
                format!("请统一 {label} 播放和录制设备的采样率"),
                None,
            ));
        }
        for item in [render, capture].into_iter().flatten() {
            if item.muted {
                report.issues.push(issue(
                    "cable_muted",
                    "虚拟声卡已静音",
                    item.name.clone(),
                    Some(item),
                ));
            }
            if item.volume < 0.5 {
                report.issues.push(issue(
                    "cable_low_volume",
                    "虚拟声卡音量过低",
                    item.name.clone(),
                    Some(item),
                ));
            }
        }
        report.installed |= render.is_some() && capture.is_some();
        report.channels.push(channel);
    }
    if !report.installed {
        report.issues.push(issue(
            "not_installed",
            "未检测到完整的 VB-CABLE 通道",
            "请安装驱动并启用播放和录制设备".into(),
            None,
        ));
    }
    report
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert_eq!(
            kind("CABLE-A Input (VB-Audio Virtual Cable)").as_deref(),
            Some("a")
        );
        assert_eq!(kind("cable output").as_deref(), Some("standard"));
        assert_eq!(kind("Headphones"), None);
    }
    #[test]
    fn obs() {
        assert_eq!(spec("a:b#c", "win", "app.exe"), "a#3Ab#23c:win:app.exe");
    }
    #[test]
    fn problems() {
        assert_eq!(diagnose(vec![]).issues[0].code, "not_installed");
        let render = AudioDeviceInfo {
            flow: "render".into(),
            is_default_console: true,
            vb_cable_kind: Some("b".into()),
            sample_rate: Some(48000),
            muted: true,
            ..Default::default()
        };
        let capture = AudioDeviceInfo {
            flow: "capture".into(),
            sample_rate: Some(44100),
            muted: false,
            volume: 1.,
            ..render.clone()
        };
        let report = diagnose(vec![render, capture]);
        assert!(report.installed);
        assert_eq!(
            report
                .issues
                .iter()
                .map(|item| item.code.as_str())
                .collect::<Vec<_>>(),
            [
                "default_render_hijacked",
                "sample_rate_mismatch",
                "cable_muted",
                "cable_low_volume"
            ]
        );
    }
}
#[cfg(windows)]
mod native {
    use super::*;
    use std::{collections::BTreeMap, ptr::null};
    use windows::{
        core::{Interface, Result, HSTRING, PWSTR},
        Win32::{
            Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
            Foundation::*,
            Media::Audio::{Endpoints::*, *},
            System::Com::{StructuredStorage::*, *},
            UI::WindowsAndMessaging::*,
        },
    };
    pub struct Apartment;
    impl Apartment {
        pub fn new() -> Result<Self> {
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            }
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    fn text(value: PWSTR) -> String {
        unsafe {
            if value.is_null() {
                return String::new();
            }
            let result = String::from_utf16_lossy(value.as_wide());
            CoTaskMemFree(Some(value.0.cast()));
            result
        }
    }
    fn enumerator() -> Result<IMMDeviceEnumerator> {
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
    }
    pub fn device(id: &str) -> Result<IMMDevice> {
        unsafe { enumerator()?.GetDevice(&HSTRING::from(id)) }
    }
    pub fn default_capture_device() -> Result<IMMDevice> {
        unsafe {
            let manager = enumerator()?;
            manager
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .or_else(|_| manager.GetDefaultAudioEndpoint(eCapture, eCommunications))
        }
    }
    fn endpoints(flow: EDataFlow) -> Result<Vec<IMMDevice>> {
        unsafe {
            let list = enumerator()?.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            (0..list.GetCount()?)
                .map(|index| list.Item(index))
                .collect()
        }
    }
    pub fn format(client: &IAudioClient) -> Result<WAVEFORMATEX> {
        unsafe {
            let ptr = client.GetMixFormat()?;
            let value = ptr.read_unaligned();
            CoTaskMemFree(Some(ptr.cast()));
            Ok(value)
        }
    }
    pub fn devices() -> Result<Vec<AudioDeviceInfo>> {
        unsafe {
            let mut items = vec![];
            let manager = enumerator()?;
            for (flow, name) in [(eRender, "render"), (eCapture, "capture")] {
                let default = |role| {
                    manager
                        .GetDefaultAudioEndpoint(flow, role)
                        .and_then(|item| item.GetId())
                        .map(text)
                        .ok()
                };
                let console = default(eConsole);
                let communications = default(eCommunications);
                for endpoint in endpoints(flow)? {
                    let id = text(endpoint.GetId()?);
                    let mut prop = endpoint
                        .OpenPropertyStore(STGM_READ)?
                        .GetValue(&PKEY_Device_FriendlyName)?;
                    let value = PropVariantToStringAlloc(&prop).map(text);
                    PropVariantClear(&mut prop)?;
                    let friendly = value?;
                    let volume: IAudioEndpointVolume = endpoint.Activate(CLSCTX_ALL, None)?;
                    let wave = endpoint
                        .Activate::<IAudioClient>(CLSCTX_ALL, None)
                        .and_then(|client| format(&client))
                        .ok();
                    items.push(AudioDeviceInfo {
                        is_default_console: console.as_ref() == Some(&id),
                        is_default_communications: communications.as_ref() == Some(&id),
                        id,
                        flow: name.into(),
                        vb_cable_kind: kind(&friendly),
                        name: friendly,
                        muted: volume.GetMute()?.as_bool(),
                        volume: volume.GetMasterVolumeLevelScalar()?,
                        sample_rate: wave.map(|value| value.nSamplesPerSec),
                        channels: wave.map(|value| value.nChannels),
                        bits_per_sample: wave.map(|value| value.wBitsPerSample),
                    });
                }
            }
            Ok(items)
        }
    }
    pub fn change_device(id: &str, gain: Option<f32>, mute: Option<bool>) -> Result<()> {
        unsafe {
            let volume: IAudioEndpointVolume = device(id)?.Activate(CLSCTX_ALL, None)?;
            if let Some(level) = gain {
                volume.SetMasterVolumeLevelScalar(level, null())?;
            }
            if let Some(flag) = mute {
                volume.SetMute(flag, null())?;
            }
            Ok(())
        }
    }
    type Titles = BTreeMap<u32, (String, String)>;
    unsafe extern "system" fn window(handle: HWND, param: LPARAM) -> windows::core::BOOL {
        if !IsWindowVisible(handle).as_bool() || GetWindow(handle, GW_OWNER).is_ok() {
            return TRUE;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(handle, Some(&mut pid));
        let titles = &mut *(param.0 as *mut Titles);
        if titles.contains_key(&pid) {
            return TRUE;
        }
        let mut title = [0; 2048];
        let mut class = [0; 256];
        let len = GetWindowTextW(handle, &mut title);
        let size = GetClassNameW(handle, &mut class);
        if len > 0 && size > 0 {
            titles.insert(
                pid,
                (
                    String::from_utf16_lossy(&title[..len as usize]),
                    String::from_utf16_lossy(&class[..size as usize]),
                ),
            );
        }
        TRUE
    }
    fn visit(
        mut action: impl FnMut(u32, bool, bool, IAudioSessionControl2) -> Result<()>,
    ) -> Result<()> {
        unsafe {
            for endpoint in endpoints(eRender)? {
                let Ok(manager) = endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)
                else {
                    continue;
                };
                let Ok(list) = manager.GetSessionEnumerator() else {
                    continue;
                };
                let count = list.GetCount().unwrap_or(0);
                for index in 0..count {
                    let Ok(raw) = list.GetSession(index) else {
                        continue;
                    };
                    let Ok(session) = raw.cast::<IAudioSessionControl2>() else {
                        continue;
                    };
                    let Ok(state) = session.GetState() else {
                        continue;
                    };
                    if state == AudioSessionStateExpired {
                        continue;
                    }
                    let Ok(pid) = session.GetProcessId() else {
                        continue;
                    };
                    let system = session.IsSystemSoundsSession() == S_OK;
                    if pid != 0 || system {
                        action(pid, system, state == AudioSessionStateActive, session)?;
                    }
                }
            }
            Ok(())
        }
    }
    pub fn change_sessions(target: u32, gain: Option<f32>, mute: Option<bool>) -> Result<()> {
        let mut found = false;
        visit(|pid, _, _, session| unsafe {
            if target != pid {
                return Ok(());
            }
            found = true;
            let volume: ISimpleAudioVolume = session.cast()?;
            if let Some(level) = gain {
                volume.SetMasterVolume(level, null())?;
            }
            if let Some(flag) = mute {
                volume.SetMute(flag, null())?;
            }
            Ok(())
        })?;
        if !found {
            return Err(windows::core::Error::new(E_FAIL, "未找到音频会话"));
        }
        Ok(())
    }
    pub fn sessions() -> Result<Vec<AudioSessionInfo>> {
        unsafe {
            let mut titles = Titles::new();
            EnumWindows(Some(window), LPARAM(&mut titles as *mut _ as isize))?;
            let mut map = BTreeMap::<u32, AudioSessionInfo>::new();
            visit(|pid, system, active, session| {
                let peak = session.cast::<IAudioMeterInformation>()?.GetPeakValue()?;
                let item = map.entry(pid).or_default();
                item.peak = item.peak.max(peak);
                if item.state == "active" {
                    return Ok(());
                }
                let volume: ISimpleAudioVolume = session.cast()?;
                item.pid = pid;
                item.is_system_sounds = system;
                item.state = if active { "active" } else { "inactive" }.into();
                item.volume = volume.GetMasterVolume()?;
                item.muted = volume.GetMute()?.as_bool();
                item.display_name = text(session.GetDisplayName()?);
                Ok(())
            })?;
            let mut processes = sysinfo::System::new();
            let pids = map
                .keys()
                .copied()
                .map(sysinfo::Pid::from_u32)
                .collect::<Vec<_>>();
            processes.refresh_processes(sysinfo::ProcessesToUpdate::Some(&pids), true);
            for item in map.values_mut() {
                let process = processes.process(sysinfo::Pid::from_u32(item.pid));
                item.process_name = if item.is_system_sounds {
                    "系统声音".into()
                } else {
                    process
                        .map(|entry| entry.name().to_string_lossy().into_owned())
                        .unwrap_or_else(|| format!("PID {}", item.pid))
                };
                item.exe_path = process
                    .and_then(|entry| entry.exe())
                    .map(|path| path.to_string_lossy().into_owned());
                if item.display_name.is_empty() || item.display_name.starts_with('@') {
                    item.display_name = item.process_name.clone();
                }
                if let Some((title, class)) = titles.remove(&item.pid) {
                    item.obs_window_spec = Some(spec(&title, &class, &item.process_name));
                    item.window_title = Some(title);
                }
            }
            Ok(map.into_values().collect())
        }
    }
}
