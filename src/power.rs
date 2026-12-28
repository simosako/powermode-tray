/// Power mode overlay GUIDs used by the undocumented powrprof.dll APIs.
/// Note: the documented GUID_POWERSCHEME_PERSONALITY Balanced GUID is
/// 381b4222-f694-41f0-9685-ff5bb260df2e, but these overlay APIs represent
/// Balanced as the null GUID.
/// Balanced:              00000000-0000-0000-0000-000000000000
/// Best Performance:      ded574b5-45a0-4f42-8737-46345c09c238
/// Best Power Efficiency: 961cc777-2547-4f9d-8174-7d86181b8a7a
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::Duration;

use windows_sys::core::GUID as WinGuid;
use windows_sys::Win32::Foundation::{HANDLE, HMODULE, WIN32_ERROR};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Power::{
    GetSystemPowerStatus, PowerSettingRegisterNotification, PowerSettingUnregisterNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, POWERBROADCAST_SETTING, SYSTEM_POWER_STATUS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

/// GUID struct matching Windows GUID layout (128-bit)
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

impl core::fmt::Debug for GUID {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

const GUID_BALANCED: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
};

const GUID_BEST_PERFORMANCE: GUID = GUID {
    data1: 0xded574b5,
    data2: 0x45a0,
    data3: 0x4f42,
    data4: [0x87, 0x37, 0x46, 0x34, 0x5c, 0x09, 0xc2, 0x38],
};

const GUID_BEST_POWER_EFFICIENCY: GUID = GUID {
    data1: 0x961cc777,
    data2: 0x2547,
    data3: 0x4f9d,
    data4: [0x81, 0x74, 0x7d, 0x86, 0x18, 0x1b, 0x8a, 0x7a],
};

const MENU_ID_BALANCED: u32 = 1001;
const MENU_ID_BEST_PERFORMANCE: u32 = 1002;
const MENU_ID_BEST_POWER_EFFICIENCY: u32 = 1003;

// Function pointer types for powrprof.dll APIs.
type FnPowerGetOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
type FnPowerSetOverlay = unsafe extern "system" fn(*const GUID) -> u32;

// Function pointer type for the ntdll.dll API used to toggle Energy Saver.
type FnRtlPublishWnfStateData =
    unsafe extern "system" fn(u64, *const c_void, *const c_void, u32, *const c_void) -> i32;

// ── Cached DLL handle ──────────────────────────────────────────
// powrprof.dll is a system DLL that stays loaded for the process lifetime.
// We load it once and cache the HMODULE to avoid repeated LoadLibraryW
// calls that would otherwise leak reference counts.

use crate::util::to_wide;

#[repr(transparent)]
struct SyncHmodule(HMODULE);

// SAFETY: This wrapper only shares a process module handle for powrprof.dll.
// The handle is initialized once, never mutated, and never freed through this
// type; it is only read to resolve function pointers.
unsafe impl Send for SyncHmodule {}
unsafe impl Sync for SyncHmodule {}

static POWRPROF_LIB: OnceLock<SyncHmodule> = OnceLock::new();
static LOG_NO_OVERLAY_GETTER: Once = Once::new();
static POWER_GET_EFFECTIVE_OVERLAY: OnceLock<Option<FnPowerGetOverlay>> = OnceLock::new();
static POWER_GET_ACTUAL_OVERLAY: OnceLock<Option<FnPowerGetOverlay>> = OnceLock::new();
static POWER_SET_ACTIVE_OVERLAY: OnceLock<Option<FnPowerSetOverlay>> = OnceLock::new();

const ENERGY_SAVER_STATUS_UNKNOWN: u32 = u32::MAX;
const ENERGY_SAVER_STATUS_OFF: u32 = 0;
const ENERGY_SAVER_STATE_QUERY_TIMEOUT: Duration = Duration::from_millis(250);

/// Undocumented WNF state behind the Energy Saver toggle in Windows Settings.
const WNF_PO_ENERGY_SAVER_OVERRIDE: u64 = 0x41c6_013d_a3bc_3075;
const ENERGY_SAVER_OVERRIDE_OFF: u32 = 0;
const ENERGY_SAVER_OVERRIDE_ON: u32 = 1;
const ENERGY_SAVER_OVERRIDE_AUTO: u32 = 2;

const GUID_ENERGY_SAVER_STATUS: WinGuid = WinGuid {
    data1: 0x550e8400,
    data2: 0xe29b,
    data3: 0x41d4,
    data4: [0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00, 0x00],
};

static ENERGY_SAVER_STATE: AtomicU32 = AtomicU32::new(ENERGY_SAVER_STATUS_UNKNOWN);
static OFF_PENDING: AtomicBool = AtomicBool::new(false);
static ENERGY_SAVER_READY: Mutex<bool> = Mutex::new(false);
static ENERGY_SAVER_READY_CVAR: Condvar = Condvar::new();
static INIT_ENERGY_SAVER: Once = Once::new();
static ENERGY_SAVER_REGISTRATION: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

fn get_powrprof_lib() -> Option<HMODULE> {
    let handle = POWRPROF_LIB.get_or_init(|| {
        let lib = unsafe { LoadLibraryW(to_wide("powrprof.dll").as_ptr()) };
        if lib.is_null() {
            crate::debug_log!("Failed to load powrprof.dll");
        }
        SyncHmodule(lib)
    }).0;
    if handle.is_null() {
        None
    } else {
        Some(handle)
    }
}

/// Dynamically load a function from powrprof.dll by name.
/// The DLL handle is cached; only one LoadLibraryW call occurs per process.
unsafe fn load_powrprof_fn(name: &[u8]) -> Option<*const ()> {
    let lib = match get_powrprof_lib() {
        Some(lib) => lib,
        None => return None,
    };
    let proc = GetProcAddress(lib, name.as_ptr());
    if proc.is_none() {
        crate::debug_log!(
            "Failed to find {:?} in powrprof.dll",
            core::str::from_utf8(&name[..name.len() - 1]).unwrap_or("?")
        );
        return None;
    }
    Some(proc.unwrap() as *const ())
}

fn get_power_get_effective_overlay() -> Option<FnPowerGetOverlay> {
    *POWER_GET_EFFECTIVE_OVERLAY.get_or_init(|| unsafe {
        load_powrprof_fn(b"PowerGetEffectiveOverlayScheme\0")
            .map(|fp| core::mem::transmute::<*const (), FnPowerGetOverlay>(fp))
    })
}

fn get_power_get_actual_overlay() -> Option<FnPowerGetOverlay> {
    *POWER_GET_ACTUAL_OVERLAY.get_or_init(|| unsafe {
        load_powrprof_fn(b"PowerGetActualOverlayScheme\0")
            .map(|fp| core::mem::transmute::<*const (), FnPowerGetOverlay>(fp))
    })
}

fn get_power_set_active_overlay() -> Option<FnPowerSetOverlay> {
    *POWER_SET_ACTIVE_OVERLAY.get_or_init(|| unsafe {
        load_powrprof_fn(b"PowerSetActiveOverlayScheme\0")
            .map(|fp| core::mem::transmute::<*const (), FnPowerSetOverlay>(fp))
    })
}

unsafe fn call_overlay_getter(_name: &str, func: FnPowerGetOverlay) -> Result<GUID, u32> {
    let mut guid = GUID_BALANCED;
    let ret = func(&mut guid);
    if ret == 0 {
        Ok(guid)
    } else {
        crate::debug_log!("{} => ret={}, guid={:?}", _name, ret, guid);
        Err(ret)
    }
}

unsafe fn call_overlay_setter(_name: &str, func: FnPowerSetOverlay, guid: &GUID) -> u32 {
    let ret = func(guid);
    crate::debug_log!("{} => ret={}", _name, ret);
    ret
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMode {
    Balanced,
    BestPerformance,
    BestPowerEfficiency,
}

impl PowerMode {
    pub fn label(self) -> &'static str {
        match self {
            PowerMode::Balanced => "Balanced",
            PowerMode::BestPerformance => "Best Performance",
            PowerMode::BestPowerEfficiency => "Best Power Efficiency",
        }
    }

    pub fn to_stored_u32(self) -> u32 {
        self as u32
    }

    pub fn from_stored_u32(value: u32) -> Option<Self> {
        match value {
            x if x == PowerMode::Balanced as u32 => Some(PowerMode::Balanced),
            x if x == PowerMode::BestPerformance as u32 => Some(PowerMode::BestPerformance),
            x if x == PowerMode::BestPowerEfficiency as u32 => Some(PowerMode::BestPowerEfficiency),
            _ => None,
        }
    }

    pub fn to_menu_id(self) -> u32 {
        match self {
            PowerMode::Balanced => MENU_ID_BALANCED,
            PowerMode::BestPerformance => MENU_ID_BEST_PERFORMANCE,
            PowerMode::BestPowerEfficiency => MENU_ID_BEST_POWER_EFFICIENCY,
        }
    }

    pub fn from_menu_id(id: u32) -> Option<Self> {
        match id {
            MENU_ID_BALANCED => Some(PowerMode::Balanced),
            MENU_ID_BEST_PERFORMANCE => Some(PowerMode::BestPerformance),
            MENU_ID_BEST_POWER_EFFICIENCY => Some(PowerMode::BestPowerEfficiency),
            _ => None,
        }
    }

    fn to_guid(self) -> GUID {
        match self {
            PowerMode::Balanced => GUID_BALANCED,
            PowerMode::BestPerformance => GUID_BEST_PERFORMANCE,
            PowerMode::BestPowerEfficiency => GUID_BEST_POWER_EFFICIENCY,
        }
    }

    fn from_guid(guid: &GUID) -> PowerMode {
        if *guid == GUID_BEST_PERFORMANCE {
            PowerMode::BestPerformance
        } else if *guid == GUID_BEST_POWER_EFFICIENCY {
            PowerMode::BestPowerEfficiency
        } else if *guid == GUID_BALANCED {
            PowerMode::Balanced
        } else {
            crate::debug_log!("Unknown power mode GUID: {:?}", guid);
            PowerMode::Balanced
        }
    }
}

fn guid_eq(left: &WinGuid, right: &WinGuid) -> bool {
    left.data1 == right.data1
        && left.data2 == right.data2
        && left.data3 == right.data3
        && left.data4 == right.data4
}

unsafe extern "system" fn energy_saver_callback(
    _context: *const c_void,
    _notification_type: u32,
    setting: *const c_void,
) -> u32 {
    if setting.is_null() {
        return 0;
    }

    let setting = &*(setting as *const POWERBROADCAST_SETTING);
    if !guid_eq(&setting.PowerSetting, &GUID_ENERGY_SAVER_STATUS) || setting.DataLength < 4 {
        return 0;
    }

    let status = ptr::read_unaligned(setting.Data.as_ptr().cast::<u32>());
    ENERGY_SAVER_STATE.store(status, Ordering::SeqCst);
    if status == ENERGY_SAVER_STATUS_OFF {
        // A later external activation must survive the pending timer.
        OFF_PENDING.store(false, Ordering::SeqCst);
    }
    crate::debug_log!(
        "energy_saver_callback => type={}, status={}",
        _notification_type,
        status
    );

    let mut ready = ENERGY_SAVER_READY
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *ready = true;
    ENERGY_SAVER_READY_CVAR.notify_all();
    0
}

pub fn init_energy_saver_tracking() {
    INIT_ENERGY_SAVER.call_once(|| unsafe {
        let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(energy_saver_callback),
            Context: ptr::null_mut(),
        };
        let mut registration: *mut c_void = ptr::null_mut();
        let result: WIN32_ERROR = PowerSettingRegisterNotification(
            &GUID_ENERGY_SAVER_STATUS,
            DEVICE_NOTIFY_CALLBACK,
            (&params as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast_mut() as HANDLE,
            &mut registration,
        );
        crate::debug_log!("PowerSettingRegisterNotification => result={}", result);

        if result != 0 {
            return;
        }

        ENERGY_SAVER_REGISTRATION.store(registration, Ordering::Release);

        let ready = ENERGY_SAVER_READY
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _ = ENERGY_SAVER_READY_CVAR
            .wait_timeout_while(ready, ENERGY_SAVER_STATE_QUERY_TIMEOUT, |ready| !*ready)
            .unwrap_or_else(|err| err.into_inner());
    });
}

pub fn shutdown_energy_saver_tracking() {
    let registration = ENERGY_SAVER_REGISTRATION.swap(ptr::null_mut(), Ordering::AcqRel);
    if registration.is_null() {
        return;
    }

    unsafe {
        let _result = PowerSettingUnregisterNotification(registration as HPOWERNOTIFY);
        crate::debug_log!("PowerSettingUnregisterNotification => result={}", _result);
    }
}

pub fn energy_saver_active() -> Option<bool> {
    resolve_energy_saver_state(
        ENERGY_SAVER_STATE.load(Ordering::SeqCst),
        system_energy_saver_active,
    )
}

fn resolve_energy_saver_state(
    energy_saver_status: u32,
    fallback: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
    // SystemStatusFlag can stay 0 during automatic activation. Prefer notifications.
    if energy_saver_status != ENERGY_SAVER_STATUS_UNKNOWN {
        let active = energy_saver_status != ENERGY_SAVER_STATUS_OFF;
        crate::debug_log!(
            "is_energy_saver_active => status={}, active={}",
            energy_saver_status,
            active
        );
        return Some(active);
    }
    fallback()
}

fn system_energy_saver_active() -> Option<bool> {
    unsafe {
        let mut status: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&mut status) == 0 {
            crate::debug_log!("GetSystemPowerStatus failed");
            return None;
        }

        crate::debug_log!("SystemStatusFlag={}", status.SystemStatusFlag);
        match status.SystemStatusFlag {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

fn requested_override(current: Option<bool>, on: bool) -> Option<u32> {
    match (current, on) {
        (Some(false), true) => Some(ENERGY_SAVER_OVERRIDE_ON),
        (Some(true), false) => Some(ENERGY_SAVER_OVERRIDE_AUTO),
        _ => None,
    }
}

/// Return whether the caller should schedule a delayed OFF check.
pub fn request_energy_saver(on: bool) -> bool {
    let value = requested_override(energy_saver_active(), on);
    // Arm before publishing so a synchronous OFF notification cancels the check.
    OFF_PENDING.store(value == Some(ENERGY_SAVER_OVERRIDE_AUTO), Ordering::SeqCst);
    if !value.is_some_and(publish_energy_saver_override) {
        OFF_PENDING.store(false, Ordering::SeqCst);
    }
    OFF_PENDING.load(Ordering::SeqCst)
}

fn take_force_off_request(pending: &AtomicBool, active: Option<bool>) -> bool {
    pending.swap(false, Ordering::SeqCst) && active == Some(true)
}

pub fn finish_energy_saver_off() {
    if take_force_off_request(&OFF_PENDING, energy_saver_active()) {
        publish_energy_saver_override(ENERGY_SAVER_OVERRIDE_OFF);
    }
}

#[cfg(test)]
mod energy_saver_tests {
    use super::*;

    #[test]
    fn automatic_activation_allows_off_even_when_system_flag_is_clear() {
        let pending = AtomicBool::new(true);
        let active = resolve_energy_saver_state(1, || Some(false));
        assert!(take_force_off_request(&pending, active));
        assert!(!take_force_off_request(&pending, active));
    }

    #[test]
    fn off_notification_or_cancelled_request_prevents_forced_off() {
        let pending = AtomicBool::new(true);
        let inactive = resolve_energy_saver_state(ENERGY_SAVER_STATUS_OFF, || Some(true));
        assert!(!take_force_off_request(&pending, inactive));
        assert!(!take_force_off_request(&pending, Some(true)));
    }

    #[test]
    fn unknown_notification_uses_system_flag_and_skips_off_on_query_failure() {
        for flag in [Some(true), Some(false), None] {
            let active = resolve_energy_saver_state(ENERGY_SAVER_STATUS_UNKNOWN, || flag);
            assert_eq!(active, flag);
            let pending = AtomicBool::new(true);
            assert_eq!(take_force_off_request(&pending, active), flag == Some(true));
        }
    }

    #[test]
    fn turning_off_tries_automatic_mode_first() {
        assert_eq!(
            requested_override(Some(true), false),
            Some(ENERGY_SAVER_OVERRIDE_AUTO)
        );
        assert_eq!(
            requested_override(Some(false), true),
            Some(ENERGY_SAVER_OVERRIDE_ON)
        );
    }

    #[test]
    fn stale_menu_or_unknown_state_does_not_write() {
        for target in [true, false] {
            assert_eq!(requested_override(Some(target), target), None);
            assert_eq!(requested_override(None, target), None);
        }
    }
}

fn energy_saver_publisher() -> Option<FnRtlPublishWnfStateData> {
    static PUBLISH: OnceLock<Option<FnRtlPublishWnfStateData>> = OnceLock::new();
    *PUBLISH.get_or_init(|| unsafe {
        let ntdll = GetModuleHandleW(to_wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            return None;
        }
        let Some(proc) = GetProcAddress(ntdll, c"RtlPublishWnfStateData".as_ptr().cast()) else {
            crate::debug_log!("Failed to find RtlPublishWnfStateData in ntdll.dll");
            return None;
        };
        // SAFETY: ntdll stays loaded for the process lifetime. The x64 signature
        // follows https://ntdoc.m417z.com/rtlpublishwnfstatedata.
        Some(core::mem::transmute::<_, FnRtlPublishWnfStateData>(proc))
    })
}

pub fn can_set_energy_saver() -> bool {
    energy_saver_publisher().is_some()
}

fn publish_energy_saver_override(value: u32) -> bool {
    let Some(publish) = energy_saver_publisher() else {
        return false;
    };
    unsafe {
        let status = publish(
            WNF_PO_ENERGY_SAVER_OVERRIDE,
            ptr::null(),
            (&value as *const u32).cast(),
            size_of::<u32>() as u32,
            ptr::null(),
        );
        crate::debug_log!("Energy Saver override {} => status={:#x}", value, status);
        status >= 0
    }
}

/// Get the current active power mode overlay via Win32 API (dynamic load).
pub fn get_current_mode() -> PowerMode {
    unsafe {
        // Try PowerGetEffectiveOverlayScheme first
        if let Some(func) = get_power_get_effective_overlay() {
            match call_overlay_getter("PowerGetEffectiveOverlayScheme", func) {
                Ok(guid) => {
                    return PowerMode::from_guid(&guid);
                }
                Err(_ret) => {}
            }
        }

        // Fallback to PowerGetActualOverlayScheme
        if let Some(func) = get_power_get_actual_overlay() {
            match call_overlay_getter("PowerGetActualOverlayScheme", func) {
                Ok(guid) => {
                    return PowerMode::from_guid(&guid);
                }
                Err(_ret) => {
                    return PowerMode::Balanced;
                }
            }
        }

        LOG_NO_OVERLAY_GETTER.call_once(|| {
            crate::debug_log!("No overlay getter available, defaulting to Balanced");
        });
        PowerMode::Balanced
    }
}

/// Set the power mode overlay via Win32 API (dynamic load).
pub fn set_mode(mode: PowerMode) {
    let guid = mode.to_guid();
    crate::debug_log!("set_mode({:?}) => guid={:?}", mode, guid);

    unsafe {
        if let Some(func) = get_power_set_active_overlay() {
            let ret = call_overlay_setter("PowerSetActiveOverlayScheme", func, &guid);
            if ret != 0 {
                crate::debug_log!("WARNING: PowerSetActiveOverlayScheme failed (ret={})", ret);
            }
        }
    }
}
