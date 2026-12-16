use super::*;
use std::ffi::c_void;
use windows::core::Result as WinResult;
use windows::{
    core::{IInspectable_Vtbl, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING, PCWSTR},
    Win32::{
        Foundation::E_INVALIDARG,
        Media::Audio::*,
        System::{Com::*, WinRT::*},
    },
};
use windows_core::imp::define_interface;
define_interface!(Policy, PolicyTable, 0xf8679f50_850a_41cf_9c72_430f290290c8);
#[repr(C)]
pub struct PolicyTable {
    base: IUnknown_Vtbl,
    unused: [usize; 10],
    set: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
}
pub fn default_device(id: &str, role: &str) -> WinResult<()> {
    unsafe {
        let policy: Policy = CoCreateInstance(
            &GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9),
            None,
            CLSCTX_ALL,
        )?;
        let roles: &[ERole] = match role {
            "all" => &[eConsole, eMultimedia, eCommunications],
            "console" => &[eConsole],
            "multimedia" => &[eMultimedia],
            "communications" => &[eCommunications],
            _ => return Err(E_INVALIDARG.into()),
        };
        let name = HSTRING::from(id);
        for role in roles {
            (policy.vtable().set)(policy.as_raw(), PCWSTR(name.as_ptr()), *role).ok()?;
        }
        Ok(())
    }
}
#[repr(C)]
pub struct RoutesTable {
    base: IInspectable_Vtbl,
    unused: [usize; 19],
    set: unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT,
    get: unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut HSTRING) -> HRESULT,
}
define_interface!(Modern, RoutesTable, 0xab3d4648_e242_459f_b02f_541c70306324);
define_interface!(Legacy, RoutesTable, 0x2a59116d_6c4f_45e0_a74f_707e3fef9258);
const PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
const SUFFIX: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";
fn factory() -> WinResult<Modern> {
    unsafe {
        let class = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        RoGetActivationFactory(&class).or_else(|_| {
            RoGetActivationFactory::<Legacy>(&class).map(|old| Modern::from_raw(old.into_raw()))
        })
    }
}
fn read(factory: &Modern, pid: u32) -> WinResult<Option<String>> {
    unsafe {
        let mut value = HSTRING::new();
        (factory.vtable().get)(factory.as_raw(), pid, eRender, eMultimedia, &mut value).ok()?;
        let name = value.to_string_lossy();
        Ok((!name.is_empty()).then(|| {
            name.trim_start_matches(PREFIX)
                .trim_end_matches(SUFFIX)
                .into()
        }))
    }
}
pub fn routes() -> WinResult<AudioAppRoutesSnapshot> {
    let factory = match factory() {
        Ok(value) => value,
        Err(err) => {
            return Ok(AudioAppRoutesSnapshot {
                reason: Some(err.to_string()),
                ..Default::default()
            })
        }
    };
    let mut items = vec![];
    for session in wasapi::sessions()?.into_iter().filter(|item| item.pid != 0) {
        items.push(AudioAppRouteItem {
            pid: session.pid,
            process_name: session.process_name,
            output_device_id: read(&factory, session.pid)?,
        });
    }
    Ok(AudioAppRoutesSnapshot {
        supported: true,
        reason: None,
        routes: items,
    })
}
fn write(pid: u32, id: Option<String>) -> WinResult<()> {
    unsafe {
        let factory = factory()?;
        let value = id
            .map(|name| HSTRING::from(format!("{PREFIX}{name}{SUFFIX}")))
            .unwrap_or_default();
        for role in [eMultimedia, eConsole] {
            (factory.vtable().set)(
                factory.as_raw(),
                pid,
                eRender,
                role,
                std::mem::transmute_copy(&value),
            )
            .ok()?;
        }
        Ok(())
    }
}
pub fn set_route(pid: u32, id: Option<String>) -> WinResult<AudioAppRouteSetResult> {
    Ok(match write(pid, id) {
        Ok(()) => AudioAppRouteSetResult {
            applied: true,
            ..Default::default()
        },
        Err(err) => {
            let opened = settings(Some("apps-volume"));
            AudioAppRouteSetResult {
                applied: false,
                fallback_opened_settings: opened.is_ok(),
                message: Some(match opened {
                    Ok(()) => err.to_string(),
                    Err(reason) => format!("{err}；{reason}"),
                }),
            }
        }
    })
}
pub fn settings(page: Option<&str>) -> Result<(), String> {
    use std::{os::windows::process::CommandExt, process::Command};
    let (exe, args): (&str, &[&str]) = match page.unwrap_or("sound") {
        "sound" => ("explorer.exe", &["ms-settings:sound"]),
        "apps-volume" => ("explorer.exe", &["ms-settings:apps-volume"]),
        "mmsys" => ("control.exe", &["mmsys.cpl", "sounds"]),
        _ => return Err("未知声音设置页面".into()),
    };
    Command::new(exe)
        .args(args)
        .creation_flags(0x08000000)
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}
