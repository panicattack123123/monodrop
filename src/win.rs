use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_BITFIELDS, BI_RGB};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OPENFILENAMEW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::{
    DragQueryFileW, SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE,
    BIF_RETURNONLYFSDIRS, BROWSEINFOW, DROPFILES, HDROP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, WM_APP, WM_HOTKEY,
    WNDCLASSW,
};

pub use mono_core::win::{
    apply_dwm_style_for_theme, get_system_dpi, hide_hwnd, hide_window_and_restore_focus,
    is_window_visible, park_hwnd_offscreen, position_hwnd_on_cursor_monitor,
    should_hide_child_tray, show_window_fullscreen_aware, to_wide, wake_hidden_hwnd, MonitorTarget,
    RevealOptions, WindowAnchor,
};

const MUTEX_NAME: &str = "Local\\MonodropSingleInstanceMutex";
const SHOW_EVENT_NAME: &str = "Local\\MonodropShowWindowEvent";
const AUTOSTART_VAL: &str = "Monodrop";
const CONTEXT_MENU_KEY: &str = "Software\\Classes\\*\\shell\\monodrop";

pub struct SingleInstanceGuard(mono_core::win::SingleInstanceGuard);

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        mono_core::win::SingleInstanceGuard::acquire(MUTEX_NAME, SHOW_EVENT_NAME).map(Self)
    }

    pub fn wait_show_until_stopped(&self) -> bool {
        self.0.wait_show_until_stopped()
    }

    pub fn signal_waiter(&self) {
        self.0.signal_waiter();
    }
}

pub fn is_autostart_enabled() -> bool {
    mono_core::win::is_autostart_enabled(AUTOSTART_VAL)
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    mono_core::win::set_autostart(AUTOSTART_VAL, enable)
}

// ---------------------------------------------------------------------------
// Single-instance IPC inbox (%TEMP%\monodrop_ipc)
// ---------------------------------------------------------------------------

fn ipc_dir() -> PathBuf {
    std::env::temp_dir().join("monodrop_ipc")
}

pub fn stage_ipc_paths(paths: &[PathBuf]) -> Option<PathBuf> {
    if paths.is_empty() {
        return None;
    }
    let dir = ipc_dir();
    let _ = std::fs::create_dir_all(&dir);
    let pid = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!("drop_{}_{}.tmp", pid, ts));
    let final_path = dir.join(format!("drop_{}_{}.txt", pid, ts));

    let mut content = String::new();
    for p in paths {
        if let Some(s) = p.to_str() {
            content.push_str(s);
            content.push('\n');
        }
    }
    if std::fs::write(&tmp, content).is_ok() && std::fs::rename(&tmp, &final_path).is_ok() {
        Some(final_path)
    } else {
        let _ = std::fs::remove_file(&tmp);
        None
    }
}

pub fn drain_ipc_paths() -> Vec<PathBuf> {
    let dir = ipc_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&p) {
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    out.push(PathBuf::from(trimmed));
                }
            }
        }
        let _ = std::fs::remove_file(&p);
    }
    out
}

// ---------------------------------------------------------------------------
// Explorer shell helpers & HKCU context menu (no UAC)
// ---------------------------------------------------------------------------

pub fn open_in_explorer(path: &Path) {
    if path.exists() && path.is_file() {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = std::process::Command::new("explorer").raw_arg(arg).spawn();
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            let _ = std::process::Command::new("explorer").arg(parent).spawn();
        }
    }
}

pub fn open_folder(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
}

pub fn is_context_menu_enabled() -> bool {
    let subkey = to_wide(CONTEXT_MENU_KEY);
    unsafe {
        let mut hkey = null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey);
        if rc == 0 {
            RegCloseKey(hkey);
            true
        } else {
            false
        }
    }
}

pub fn set_context_menu(enable: bool, label: &str) -> Result<(), String> {
    if enable {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
        let exe_str = exe.display().to_string();
        let cmd_str = format!("\"{}\" \"%1\"", exe_str);
        let icon_str = format!("\"{}\",0", exe_str);
        reg_set_sz(CONTEXT_MENU_KEY, None, label)?;
        reg_set_sz(CONTEXT_MENU_KEY, Some("Icon"), &icon_str)?;
        reg_set_sz(&format!("{}\\command", CONTEXT_MENU_KEY), None, &cmd_str)?;
    } else {
        let wide = to_wide(CONTEXT_MENU_KEY);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
        }
    }
    Ok(())
}

fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let data_w = to_wide(data);
    let name_w = value_name.map(to_wide);
    unsafe {
        let mut hkey = null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut hkey,
            null_mut(),
        );
        if rc != 0 {
            return Err(format!("RegCreateKeyExW failed: {}", rc));
        }
        let rc2 = RegSetValueExW(
            hkey,
            name_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null()),
            0,
            REG_SZ,
            data_w.as_ptr() as *const u8,
            (data_w.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(format!("RegSetValueExW failed: {}", rc2));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Native Win32 file & folder pickers
// ---------------------------------------------------------------------------

pub fn pick_files(owner_hwnd: isize, title: &str) -> Vec<PathBuf> {
    let filter_str = "All files (*.*)\0*.*\0\0";
    let filter_w: Vec<u16> = filter_str.encode_utf16().collect();
    let title_w = to_wide(title);
    let mut file_buf = vec![0u16; 32768];

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner_hwnd as _;
    ofn.lpstrFilter = filter_w.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title_w.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;

    if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
        return Vec::new();
    }

    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < file_buf.len() {
        let mut end = start;
        while end < file_buf.len() && file_buf[end] != 0 {
            end += 1;
        }
        if end == start {
            break;
        }
        parts.push(String::from_utf16_lossy(&file_buf[start..end]));
        start = end + 1;
    }

    if parts.is_empty() {
        Vec::new()
    } else if parts.len() == 1 {
        vec![PathBuf::from(&parts[0])]
    } else {
        let dir = PathBuf::from(&parts[0]);
        parts[1..].iter().map(|name| dir.join(name)).collect()
    }
}

pub fn pick_folder(owner_hwnd: isize, title: &str) -> Option<PathBuf> {
    let title_w = to_wide(title);
    unsafe {
        let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let did_init = hr == 0 || hr == 1;

        let mut bi: BROWSEINFOW = std::mem::zeroed();
        bi.hwndOwner = owner_hwnd as _;
        bi.lpszTitle = title_w.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

        let pidl = SHBrowseForFolderW(&mut bi);
        let result = if !pidl.is_null() {
            let mut path_buf = [0u16; 1024];
            let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr());
            CoTaskMemFree(pidl as *const _);
            if ok != 0 {
                let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
                (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&path_buf[..len])))
            } else {
                None
            }
        } else {
            None
        };

        if did_init {
            CoUninitialize();
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Clipboard (text, files, and CF_DIB screenshots -> PNG)
// ---------------------------------------------------------------------------

unsafe fn try_open_clipboard() -> bool {
    for _ in 0..4 {
        if OpenClipboard(null_mut()) != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    false
}

pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * 2;

    unsafe {
        if !try_open_clipboard() {
            return Err("OpenClipboard failed".into());
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return Err("EmptyClipboard failed".into());
        }
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes);
        if hmem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc failed".into());
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("GlobalLock failed".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr, bytes);
        GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT as u32, hmem).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("SetClipboardData failed".into());
        }
        CloseClipboard();
        Ok(())
    }
}

pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("File not found".into());
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path_str = abs.to_string_lossy();
    let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);

    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    wide.push(0);
    wide.push(0);

    let header_size = std::mem::size_of::<DROPFILES>();
    let data_bytes = wide.len() * 2;
    let total_bytes = header_size + data_bytes;

    unsafe {
        if !try_open_clipboard() {
            return Err("OpenClipboard failed".into());
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return Err("EmptyClipboard failed".into());
        }
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes);
        if hmem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc failed".into());
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("GlobalLock failed".into());
        }
        let df = DROPFILES {
            pFiles: header_size as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: 0,
            fWide: 1,
        };
        std::ptr::write(ptr as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr() as *const u8,
            ptr.add(header_size),
            data_bytes,
        );
        GlobalUnlock(hmem);

        if SetClipboardData(CF_HDROP as u32, hmem).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("SetClipboardData failed".into());
        }
        CloseClipboard();
        Ok(())
    }
}

pub enum ClipboardPayload {
    Files(Vec<PathBuf>),
    ImagePng(Vec<u8>),
    Text(String),
}

/// Reads the highest-fidelity payload currently on the Windows clipboard (files > image > text).
pub fn read_clipboard_payload() -> Option<ClipboardPayload> {
    unsafe {
        if !try_open_clipboard() {
            return None;
        }
        let result = if IsClipboardFormatAvailable(CF_HDROP as u32) != 0 {
            read_hdrop_open().map(ClipboardPayload::Files)
        } else if IsClipboardFormatAvailable(CF_DIB as u32) != 0 {
            read_dib_png_open().map(ClipboardPayload::ImagePng)
        } else if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) != 0 {
            read_text_open().map(ClipboardPayload::Text)
        } else {
            None
        };
        CloseClipboard();
        result
    }
}

/// Reads only files or screenshot image from clipboard (used when text input has focus).
pub fn read_clipboard_media_only() -> Option<ClipboardPayload> {
    unsafe {
        if !try_open_clipboard() {
            return None;
        }
        let result = if IsClipboardFormatAvailable(CF_HDROP as u32) != 0 {
            read_hdrop_open().map(ClipboardPayload::Files)
        } else if IsClipboardFormatAvailable(CF_DIB as u32) != 0 {
            read_dib_png_open().map(ClipboardPayload::ImagePng)
        } else {
            None
        };
        CloseClipboard();
        result
    }
}

unsafe fn read_text_open() -> Option<String> {
    let h = GetClipboardData(CF_UNICODETEXT as u32);
    if h.is_null() {
        return None;
    }
    let size = GlobalSize(h);
    if size < 2 {
        return None;
    }
    let ptr = GlobalLock(h) as *const u16;
    if ptr.is_null() {
        return None;
    }
    let max_u16 = size / 2;
    let slice = std::slice::from_raw_parts(ptr, max_u16);
    let len = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
    let s = String::from_utf16_lossy(&slice[..len]);
    GlobalUnlock(h);
    if s.trim().is_empty() { None } else { Some(s) }
}

unsafe fn read_hdrop_open() -> Option<Vec<PathBuf>> {
    let h = GetClipboardData(CF_HDROP as u32) as HDROP;
    if h.is_null() {
        return None;
    }
    let count = DragQueryFileW(h, u32::MAX, null_mut(), 0);
    if count == 0 {
        return None;
    }
    let mut paths = Vec::new();
    for i in 0..count.min(64) {
        let len = DragQueryFileW(h, i, null_mut(), 0);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
        if copied > 0 {
            let p = PathBuf::from(String::from_utf16_lossy(&buf[..copied as usize]));
            if p.is_file() {
                paths.push(p);
            }
        }
    }
    if paths.is_empty() { None } else { Some(paths) }
}

unsafe fn read_dib_png_open() -> Option<Vec<u8>> {
    let h = GetClipboardData(CF_DIB as u32);
    if h.is_null() {
        return None;
    }
    let size = GlobalSize(h);
    if size < std::mem::size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let ptr = GlobalLock(h) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
    GlobalUnlock(h);

    let (w, h_px, rgba) = decode_dib_to_rgba(&bytes)?;
    let img = image::RgbaImage::from_raw(w, h_px, rgba)?;
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .ok()?;
    Some(png_bytes)
}

fn extract_channel(px: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let shifted = mask >> shift;
    if shifted == 0 {
        return 0;
    }
    let v = (px & mask) >> shift;
    if shifted == 0xFF {
        v as u8
    } else {
        ((v as u64 * 255 + (shifted as u64 / 2)) / shifted as u64) as u8
    }
}

fn decode_dib_to_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < std::mem::size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let hdr: BITMAPINFOHEADER = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
    let header_size = hdr.biSize as usize;
    if header_size < 40 || header_size > bytes.len() {
        return None;
    }
    let w = hdr.biWidth;
    let h_signed = hdr.biHeight;
    let height = h_signed.unsigned_abs();
    if w <= 0 || height == 0 || w > 8192 || height > 8192 {
        return None;
    }
    let width = w as u32;
    let top_down = h_signed < 0;
    let bpp = hdr.biBitCount;
    if bpp != 24 && bpp != 32 {
        return None;
    }
    if hdr.biCompression != BI_RGB && hdr.biCompression != BI_BITFIELDS {
        return None;
    }
    if hdr.biCompression == BI_BITFIELDS && bpp != 32 {
        return None;
    }

    let extra_masks = if hdr.biCompression == BI_BITFIELDS && header_size == 40 {
        12
    } else {
        0
    };
    let masks = if hdr.biCompression == BI_BITFIELDS {
        if bytes.len() < 52 {
            return None;
        }
        let r = u32::from_le_bytes(bytes[40..44].try_into().ok()?);
        let g = u32::from_le_bytes(bytes[44..48].try_into().ok()?);
        let b = u32::from_le_bytes(bytes[48..52].try_into().ok()?);
        let a = if header_size >= 56 && bytes.len() >= 56 {
            u32::from_le_bytes(bytes[52..56].try_into().ok()?)
        } else {
            !(r | g | b)
        };
        Some((r, g, b, a))
    } else {
        None
    };

    let palette_bytes = (hdr.biClrUsed as usize).checked_mul(4)?;
    let offset = header_size
        .checked_add(extra_masks)?
        .checked_add(palette_bytes)?;
    let stride = (((width as usize) * (bpp as usize) + 31) / 32) * 4;
    let needed = stride.checked_mul(height as usize)?;
    if bytes.len() < offset.checked_add(needed)? {
        return None;
    }

    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut any_alpha = false;
    for y in 0..height as usize {
        let src_row = if top_down { y } else { (height as usize) - 1 - y };
        let row = &bytes[offset + src_row * stride..offset + (src_row + 1) * stride];
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        if bpp == 24 {
            for x in 0..width as usize {
                let s = x * 3;
                let d = x * 4;
                dst_row[d] = row[s + 2];
                dst_row[d + 1] = row[s + 1];
                dst_row[d + 2] = row[s];
                dst_row[d + 3] = 255;
            }
            any_alpha = true;
        } else if let Some((rm, gm, bm, am)) = masks {
            for x in 0..width as usize {
                let s = x * 4;
                let px = u32::from_le_bytes([row[s], row[s + 1], row[s + 2], row[s + 3]]);
                let a = if am != 0 { extract_channel(px, am) } else { 255 };
                if a != 0 {
                    any_alpha = true;
                }
                let d = x * 4;
                dst_row[d] = extract_channel(px, rm);
                dst_row[d + 1] = extract_channel(px, gm);
                dst_row[d + 2] = extract_channel(px, bm);
                dst_row[d + 3] = a;
            }
        } else {
            for x in 0..width as usize {
                let s = x * 4;
                let a = row[s + 3];
                if a != 0 {
                    any_alpha = true;
                }
                let d = x * 4;
                dst_row[d] = row[s + 2];
                dst_row[d + 1] = row[s + 1];
                dst_row[d + 2] = row[s];
                dst_row[d + 3] = a;
            }
        }
    }
    // Many Windows apps leave alpha=0 in 32-bit CF_DIB screenshots
    if !any_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Some((width, height, rgba))
}

// ---------------------------------------------------------------------------
// Optional Global Hotkey (Ctrl + Alt + D) on a dedicated message-only HWND
// ---------------------------------------------------------------------------

const HOTKEY_ID: i32 = 1;
const WM_SET_HOTKEY: u32 = WM_APP + 10;
const WM_SHUTDOWN_HOTKEY: u32 = WM_APP + 11;
const VK_D: u32 = 0x44;

struct HotkeyCtx {
    on_trigger: Box<dyn Fn() + Send + Sync>,
    registered: Arc<AtomicBool>,
}

pub struct HotkeyHandle {
    hwnd: Arc<AtomicIsize>,
    registered: Arc<AtomicBool>,
}

impl HotkeyHandle {
    pub fn spawn(initial_enabled: bool, on_trigger: impl Fn() + Send + Sync + 'static) -> Self {
        let hwnd_slot = Arc::new(AtomicIsize::new(0));
        let registered = Arc::new(AtomicBool::new(false));
        let hwnd_bg = hwnd_slot.clone();
        let reg_bg = registered.clone();

        std::thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(null());
            let class_name = to_wide("MonodropHotkeyHiddenWnd");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hotkey_wnd_proc),
                hInstance: hinst,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                return;
            }
            let ctx_box = Box::new(HotkeyCtx {
                on_trigger: Box::new(on_trigger),
                registered: reg_bg.clone(),
            });
            let ctx_ptr = Box::into_raw(ctx_box);
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                ctx_ptr as isize,
            );
            hwnd_bg.store(hwnd as isize, Ordering::SeqCst);

            if initial_enabled {
                let ok = RegisterHotKey(
                    hwnd,
                    HOTKEY_ID,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    VK_D,
                ) != 0;
                reg_bg.store(ok, Ordering::SeqCst);
            }

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            UnregisterHotKey(hwnd, HOTKEY_ID);
            DestroyWindow(hwnd);
            drop(Box::from_raw(ctx_ptr));
        });

        Self {
            hwnd: hwnd_slot,
            registered,
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_SET_HOTKEY, usize::from(enabled), 0);
            }
        }
    }

    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::Relaxed)
    }

    pub fn shutdown(&self) {
        let raw = self.hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_SHUTDOWN_HOTKEY, 0, 0);
            }
        }
    }
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
        hwnd,
        windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
    ) as *const HotkeyCtx;

    match msg {
        WM_HOTKEY if wparam as i32 == HOTKEY_ID => {
            if !ptr.is_null() {
                ((*ptr).on_trigger)();
            }
            0
        }
        WM_SET_HOTKEY => {
            UnregisterHotKey(hwnd, HOTKEY_ID);
            let ok = if wparam != 0 {
                RegisterHotKey(hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_D) != 0
            } else {
                false
            };
            if !ptr.is_null() {
                (*ptr).registered.store(ok, Ordering::SeqCst);
            }
            0
        }
        WM_SHUTDOWN_HOTKEY => {
            UnregisterHotKey(hwnd, HOTKEY_ID);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
