use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY, WM_USER};

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_NOREPEAT: u32 = 0x4000;

pub const WM_RELOAD_HOTKEY: u32 = WM_USER + 101;
pub const WM_RELOAD_TRANS_HOTKEY: u32 = WM_USER + 102;
const HOTKEY_ID: i32 = 9001;
const TRANSLATE_HOTKEY_ID: i32 = 9002;

unsafe extern "system" {
    fn RegisterHotKey(
        hwnd: *mut core::ffi::c_void,
        id: i32,
        fsmodifiers: u32,
        vk: u32,
    ) -> i32;

    fn UnregisterHotKey(hwnd: *mut core::ffi::c_void, id: i32) -> i32;

    fn GetCurrentThreadId() -> u32;

    fn PostThreadMessageW(
        idthread: u32,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> i32;
}

type HotkeyCallback = Box<dyn Fn() + Send + 'static>;
type ReloadReply = OnceLock<Mutex<Option<mpsc::SyncSender<Result<(), String>>>>>;

static RUNNING: AtomicBool = AtomicBool::new(true);
static HOTKEY_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static CURRENT_MOD: AtomicU32 = AtomicU32::new(MOD_ALT | MOD_NOREPEAT);
static CURRENT_VK: AtomicU32 = AtomicU32::new(0x51); // 'Q'
static CURRENT_TRANS_MOD: AtomicU32 = AtomicU32::new(MOD_ALT | MOD_NOREPEAT);
static CURRENT_TRANS_VK: AtomicU32 = AtomicU32::new(0x54); // 'T'
static TRANSLATE_CALLBACK: OnceLock<Mutex<Option<HotkeyCallback>>> = OnceLock::new();
static RELOAD_HUD_REPLY: ReloadReply = OnceLock::new();
static RELOAD_TRANS_REPLY: ReloadReply = OnceLock::new();

pub fn is_no_modifier(modifier: &str) -> bool {
    matches!(
        modifier.trim().to_ascii_lowercase().as_str(),
        "" | "none" | "tanpa" | "single" | "-" | "none (1-key)" | "tanpa (1 tombol)"
    )
}

pub fn is_safe_single_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_uppercase().as_str(),
        "F1" | "F2"
            | "F3"
            | "F4"
            | "F5"
            | "F6"
            | "F7"
            | "F8"
            | "F9"
            | "F10"
            | "F11"
            | "F12"
            | "`"
            | "~"
            | "TILDE"
            | "INSERT"
            | "INS"
            | "PAUSE"
            | "SCROLL"
            | "SCROLLLOCK"
            | "HOME"
            | "END"
            | "PGUP"
            | "PAGEUP"
            | "PGDN"
            | "PAGEDOWN"
    )
}

pub fn format_shortcut(modifier: &str, key: &str) -> String {
    let k = key.trim();
    if is_no_modifier(modifier) {
        k.to_string()
    } else {
        format!("{}+{k}", modifier.trim())
    }
}

pub fn parse_modifier_code(modifier: &str) -> u32 {
    if is_no_modifier(modifier) {
        return MOD_NOREPEAT;
    }
    let mut mods = MOD_NOREPEAT;
    match modifier.trim().to_lowercase().as_str() {
        "ctrl" | "control" => mods |= MOD_CONTROL,
        "shift" => mods |= MOD_SHIFT,
        "ctrl_shift" | "ctrl+shift" => mods |= MOD_CONTROL | MOD_SHIFT,
        "ctrl_alt" | "ctrl+alt" | "alt_ctrl" => mods |= MOD_CONTROL | MOD_ALT,
        "alt_shift" | "alt+shift" => mods |= MOD_ALT | MOD_SHIFT,
        _ => mods |= MOD_ALT, // default Alt
    }
    mods
}

pub fn parse_key_code(key: &str) -> u32 {
    match key.trim().to_uppercase().as_str() {
        "SPACE" => 0x20,
        "TILDE" | "`" | "~" => 0xC0,
        "TAB" => 0x09,
        "INSERT" | "INS" => 0x2D,
        "PAUSE" => 0x13,
        "SCROLL" | "SCROLLLOCK" => 0x91,
        "HOME" => 0x24,
        "END" => 0x23,
        "PGUP" | "PAGEUP" => 0x21,
        "PGDN" | "PAGEDOWN" => 0x22,
        "F1" => 0x70,
        "F2" => 0x71,
        "F3" => 0x72,
        "F4" => 0x73,
        "F5" => 0x74,
        "F6" => 0x75,
        "F7" => 0x76,
        "F8" => 0x77,
        "F9" => 0x78,
        "F10" => 0x79,
        "F11" => 0x7A,
        "F12" => 0x7B,
        "A" => 0x41,
        "B" => 0x42,
        "C" => 0x43,
        "D" => 0x44,
        "E" => 0x45,
        "F" => 0x46,
        "G" => 0x47,
        "H" => 0x48,
        "I" => 0x49,
        "J" => 0x4A,
        "K" => 0x4B,
        "L" => 0x4C,
        "M" => 0x4D,
        "N" => 0x4E,
        "O" => 0x4F,
        "P" => 0x50,
        "Q" => 0x51,
        "R" => 0x52,
        "S" => 0x53,
        "T" => 0x54,
        "U" => 0x55,
        "V" => 0x56,
        "W" => 0x57,
        "X" => 0x58,
        "Y" => 0x59,
        "Z" => 0x5A,
        _ => 0x51, // default Q
    }
}

fn validate_shortcut(modifier: &str, key: &str) -> Result<(u32, u32), String> {
    if is_no_modifier(modifier) && !is_safe_single_key(key) {
        return Err(crate::modules::i18n::tr(
            "Untuk mode 1 tombol, gunakan F1–F12, ~, Insert, Pause, Home/End, atau PgUp/PgDn agar tidak mengganggu mengetik.",
            "For 1-key mode, choose F1–F12, ~, Insert, Pause, Home/End, or PgUp/PgDn so normal typing is unaffected.",
        )
        .to_string());
    }
    Ok((parse_modifier_code(modifier), parse_key_code(key)))
}

fn send_reload_reply(slot: &ReloadReply, res: Result<(), String>) {
    if let Some(lock) = slot.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(res);
            }
        }
    }
}

fn apply_hotkey_reload(
    mod_atom: &AtomicU32,
    vk_atom: &AtomicU32,
    reply_slot: &ReloadReply,
    msg_id: u32,
    modifier: &str,
    key: &str,
) -> Result<(), String> {
    let (mods, vk) = validate_shortcut(modifier, key)?;
    let thread_id = HOTKEY_THREAD_ID.load(Ordering::SeqCst);
    if thread_id == 0 {
        mod_atom.store(mods, Ordering::SeqCst);
        vk_atom.store(vk, Ordering::SeqCst);
        return Ok(());
    }

    let (tx, rx) = mpsc::sync_channel(1);
    let lock = reply_slot.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(tx);
    }

    let prev_m = mod_atom.swap(mods, Ordering::SeqCst);
    let prev_v = vk_atom.swap(vk, Ordering::SeqCst);

    let posted = unsafe { PostThreadMessageW(thread_id, msg_id, 0, 0) != 0 };
    if !posted {
        mod_atom.store(prev_m, Ordering::SeqCst);
        vk_atom.store(prev_v, Ordering::SeqCst);
        if let Ok(mut guard) = lock.lock() {
            guard.take();
        }
        return Ok(());
    }

    match rx.recv_timeout(Duration::from_millis(400)) {
        Ok(res) => res,
        Err(_) => Ok(()),
    }
}

pub fn update_global_hotkey(modifier: &str, key: &str) -> Result<(), String> {
    apply_hotkey_reload(
        &CURRENT_MOD,
        &CURRENT_VK,
        &RELOAD_HUD_REPLY,
        WM_RELOAD_HOTKEY,
        modifier,
        key,
    )
}

pub fn update_translate_hotkey(modifier: &str, key: &str) -> Result<(), String> {
    apply_hotkey_reload(
        &CURRENT_TRANS_MOD,
        &CURRENT_TRANS_VK,
        &RELOAD_TRANS_REPLY,
        WM_RELOAD_TRANS_HOTKEY,
        modifier,
        key,
    )
}

pub fn set_translate_hotkey_callback(on_translate: Box<dyn Fn() + Send + 'static>) {
    let lock = TRANSLATE_CALLBACK.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(on_translate);
    }
}

unsafe fn reload_registered_hotkey(
    id: i32,
    prev_m: &mut u32,
    prev_v: &mut u32,
    mod_atom: &AtomicU32,
    vk_atom: &AtomicU32,
    reply_slot: &ReloadReply,
) {
    let new_m = mod_atom.load(Ordering::SeqCst);
    let new_v = vk_atom.load(Ordering::SeqCst);
    UnregisterHotKey(null_mut(), id);
    if RegisterHotKey(null_mut(), id, new_m, new_v) != 0 {
        *prev_m = new_m;
        *prev_v = new_v;
        send_reload_reply(reply_slot, Ok(()));
    } else {
        // Roll back to previous working registration and report error.
        let _ = RegisterHotKey(null_mut(), id, *prev_m, *prev_v);
        mod_atom.store(*prev_m, Ordering::SeqCst);
        vk_atom.store(*prev_v, Ordering::SeqCst);
        send_reload_reply(
            reply_slot,
            Err(crate::modules::i18n::tr(
                "Tombol sudah dipakai aplikasi lain atau Windows.",
                "Key is already registered by another app or Windows.",
            )
            .to_string()),
        );
    }
}

/// Runs a Win32 message loop on its own thread. `on_summon` is called every
/// time the hotkey fires (already after the foreground window was recorded).
pub fn start_global_hotkey_listener(on_summon: Box<dyn Fn() + Send + 'static>) {
    thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        HOTKEY_THREAD_ID.store(tid, Ordering::SeqCst);

        let mut current_m = CURRENT_MOD.load(Ordering::SeqCst);
        let mut current_v = CURRENT_VK.load(Ordering::SeqCst);
        let mut trans_m = CURRENT_TRANS_MOD.load(Ordering::SeqCst);
        let mut trans_v = CURRENT_TRANS_VK.load(Ordering::SeqCst);

        if RegisterHotKey(null_mut(), HOTKEY_ID, current_m, current_v) == 0 {
            #[cfg(debug_assertions)]
            eprintln!("[Global Hotkey] Gagal mendaftarkan hotkey awal");
        }
        if RegisterHotKey(null_mut(), TRANSLATE_HOTKEY_ID, trans_m, trans_v) == 0 {
            #[cfg(debug_assertions)]
            eprintln!("[Global Hotkey] Gagal mendaftarkan hotkey translate awal");
        }

        let mut msg: MSG = std::mem::zeroed();
        while RUNNING.load(Ordering::SeqCst) {
            if GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_ID as usize {
                    // 0. Rekam window aktif pengguna (misal game) sebelum Mini Assistant mengambil fokus
                    crate::modules::window_detector::record_foreground_window();

                    // The UI layer decides what to do (show window, switch mode).
                    on_summon();
                } else if msg.message == WM_HOTKEY && msg.wParam == TRANSLATE_HOTKEY_ID as usize {
                    crate::modules::window_detector::record_foreground_window();
                    if let Some(lock) = TRANSLATE_CALLBACK.get() {
                        if let Ok(guard) = lock.lock() {
                            if let Some(cb) = guard.as_ref() {
                                cb();
                            }
                        }
                    }
                } else if msg.message == WM_RELOAD_HOTKEY {
                    reload_registered_hotkey(
                        HOTKEY_ID,
                        &mut current_m,
                        &mut current_v,
                        &CURRENT_MOD,
                        &CURRENT_VK,
                        &RELOAD_HUD_REPLY,
                    );
                } else if msg.message == WM_RELOAD_TRANS_HOTKEY {
                    reload_registered_hotkey(
                        TRANSLATE_HOTKEY_ID,
                        &mut trans_m,
                        &mut trans_v,
                        &CURRENT_TRANS_MOD,
                        &CURRENT_TRANS_VK,
                        &RELOAD_TRANS_REPLY,
                    );
                }
            }
        }

        UnregisterHotKey(null_mut(), HOTKEY_ID);
        UnregisterHotKey(null_mut(), TRANSLATE_HOTKEY_ID);
    });
}

/// Posts the same message the OS sends when the hotkey is pressed. Used by the
/// test driver so the whole listener path (message loop -> callback) is
/// exercised without a physical keypress.
pub fn simulate_hotkey() -> bool {
    let tid = HOTKEY_THREAD_ID.load(Ordering::SeqCst);
    if tid == 0 {
        return false;
    }
    unsafe { PostThreadMessageW(tid, WM_HOTKEY, HOTKEY_ID as usize, 0) != 0 }
}

pub fn simulate_translate_hotkey() -> bool {
    let tid = HOTKEY_THREAD_ID.load(Ordering::SeqCst);
    if tid == 0 {
        return false;
    }
    unsafe { PostThreadMessageW(tid, WM_HOTKEY, TRANSLATE_HOTKEY_ID as usize, 0) != 0 }
}

/// Signals the background Win32 hotkey thread to unregister global hotkeys and exit.
pub fn stop_global_hotkeys() {
    RUNNING.store(false, Ordering::SeqCst);
    let tid = HOTKEY_THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        const WM_QUIT: u32 = 0x0012;
        unsafe {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_one_key_modifiers_safe_keys_and_formatting() {
        assert!(is_no_modifier("None"));
        assert!(is_no_modifier("tanpa (1 tombol)"));
        assert!(is_no_modifier(""));
        assert!(!is_no_modifier("Alt"));

        assert_eq!(parse_modifier_code("None"), MOD_NOREPEAT);
        assert_eq!(parse_modifier_code("Alt"), MOD_ALT | MOD_NOREPEAT);
        assert_eq!(parse_modifier_code("Ctrl+Alt"), MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);

        assert_eq!(parse_key_code("F1"), 0x70);
        assert_eq!(parse_key_code("F11"), 0x7A);
        assert_eq!(parse_key_code("Insert"), 0x2D);
        assert_eq!(parse_key_code("Pause"), 0x13);
        assert_eq!(parse_key_code("~"), 0xC0);

        assert!(is_safe_single_key("F1"));
        assert!(is_safe_single_key("Insert"));
        assert!(is_safe_single_key("~"));
        assert!(!is_safe_single_key("T"));
        assert!(!is_safe_single_key("R"));

        assert_eq!(format_shortcut("None", "F1"), "F1");
        assert_eq!(format_shortcut("Alt", "R"), "Alt+R");

        assert!(validate_shortcut("None", "T").is_err());
        assert_eq!(validate_shortcut("None", "F1").unwrap(), (MOD_NOREPEAT, 0x70));
    }
}
