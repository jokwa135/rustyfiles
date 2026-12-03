//! Windows system-wide theme, dark/light mode, accent/titlebar, and classic Win32 colour control.
//!
//! Used by RustyFiles's local Windows System Theme sync so changing a theme or accent in RustyFiles
//! updates Windows itself (Notepad, Settings, Explorer, titlebars, borders, and classic controls).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{COLORREF, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_MENU, COLOR_MENUTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT,
    SetSysColors,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE};
use windows::core::{BSTR, GUID, HRESULT, Interface};

const CLSID_THEME_MANAGER: GUID = GUID::from_u128(0xC04B329E_5823_4415_9C93_BA44688947B0);
const IID_ITHEME_MANAGER: GUID = GUID::from_u128(0x0646EBBE_C1B7_4045_8FD0_FFD65D3FC792);
const WM_DWMCOLORIZATIONCOLORCHANGED: u32 = 0x0320;

const KEY_PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
const KEY_THEMES: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes";
const KEY_EXPLORER_ACCENT: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent";
const KEY_DWM: &str = r"Software\Microsoft\Windows\DWM";
const KEY_DESKTOP: &str = r"Control Panel\Desktop";
const KEY_COLORS: &str = r"Control Panel\Colors";

/// An installed `.theme` entry discovered in Windows's theme folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemThemeEntry {
    pub name: String,
    pub path: PathBuf,
}

/// Snapshot of the user's previous Windows theme settings so it can be restored cleanly.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThemeBackup {
    pub theme_path: String,
    pub apps_light: u32,
    pub system_light: u32,
    pub accent_color: Option<u32>,
    pub color_prevalence: Option<u32>,
    pub wallpaper: Option<String>,
    pub wallpaper_style: Option<String>,
    pub tile_wallpaper: Option<String>,
    #[serde(default)]
    pub sys_colors: BTreeMap<String, String>,
}

fn read_hkcu_u32(subkey: &str, name: &str) -> Option<u32> {
    windows_registry::CURRENT_USER.open(subkey).ok()?.get_u32(name).ok()
}

fn read_hkcu_string(subkey: &str, name: &str) -> Option<String> {
    windows_registry::CURRENT_USER.open(subkey).ok()?.get_string(name).ok()
}

fn write_hkcu_u32(subkey: &str, name: &str, val: u32) -> anyhow::Result<()> {
    let key = windows_registry::CURRENT_USER.create(subkey).with_context(|| format!("open/create HKCU\\{subkey}"))?;
    key.set_u32(name, val).with_context(|| format!("write HKCU\\{subkey}\\{name}"))?;
    Ok(())
}

fn write_hkcu_string(subkey: &str, name: &str, val: &str) -> anyhow::Result<()> {
    let key = windows_registry::CURRENT_USER.create(subkey).with_context(|| format!("open/create HKCU\\{subkey}"))?;
    key.set_string(name, val).with_context(|| format!("write HKCU\\{subkey}\\{name}"))?;
    Ok(())
}

fn write_hkcu_bytes(subkey: &str, name: &str, val: &[u8]) -> anyhow::Result<()> {
    let key = windows_registry::CURRENT_USER.create(subkey).with_context(|| format!("open/create HKCU\\{subkey}"))?;
    let v = windows_registry::Value::from(val);
    key.set_value(name, &v).with_context(|| format!("write HKCU\\{subkey}\\{name}"))?;
    Ok(())
}

fn parse_theme_display_name(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Theme".into());
    let Ok(bytes) = std::fs::read(path) else { return stem };
    let text = String::from_utf8_lossy(&bytes);
    let mut in_theme = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_theme = line.eq_ignore_ascii_case("[Theme]");
            continue;
        }
        if in_theme && let Some((k, v)) = line.split_once('=') && k.trim().eq_ignore_ascii_case("DisplayName") {
            let v = v.trim();
            if !v.is_empty() && !v.starts_with('@') {
                return v.to_string();
            }
        }
    }
    stem
}

/// Lists installed `.theme` files from `%WINDIR%\Resources\Themes` and `%LOCALAPPDATA%\Microsoft\Windows\Themes`.
pub fn list_windows_themes() -> Vec<SystemThemeEntry> {
    let mut dirs = Vec::new();
    if let Some(w) = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot")) {
        dirs.push(PathBuf::from(w).join("Resources").join("Themes"));
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(la).join("Microsoft").join("Windows").join("Themes"));
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(ext) = p.extension().and_then(|e| e.to_str()) else { continue };
            if !ext.eq_ignore_ascii_case("theme") {
                continue;
            }
            let fname = p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if fname == "custom.theme" {
                continue;
            }
            if seen.insert(p.to_string_lossy().to_ascii_lowercase()) {
                out.push(SystemThemeEntry { name: parse_theme_display_name(&p), path: p });
            }
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

/// Current active `.theme` path from the registry.
pub fn current_windows_theme() -> Option<String> {
    read_hkcu_string(KEY_THEMES, "CurrentTheme").filter(|s| !s.trim().is_empty())
}

const SYS_COLOR_KEYS: [(i32, &str); 8] = [
    (COLOR_WINDOW.0, "Window"),
    (COLOR_WINDOWTEXT.0, "WindowText"),
    (COLOR_MENU.0, "Menu"),
    (COLOR_MENUTEXT.0, "MenuText"),
    (COLOR_BTNFACE.0, "ButtonFace"),
    (COLOR_BTNTEXT.0, "ButtonText"),
    (COLOR_HIGHLIGHT.0, "Hilight"),
    (COLOR_HIGHLIGHTTEXT.0, "HilightText"),
];

/// Classic Win32 system colours applied via `SetSysColors` and `HKCU\Control Panel\Colors`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysColorPalette {
    pub window_bg: Option<u32>,
    pub window_text: Option<u32>,
    pub menu_bg: Option<u32>,
    pub menu_text: Option<u32>,
    pub btn_face: Option<u32>,
    pub btn_text: Option<u32>,
    pub highlight: Option<u32>,
    pub highlight_text: Option<u32>,
}

/// Builds a classic Win32 colour palette matching Light / Dark / OLED Black mode + accent.
pub fn sys_colors_for_mode(dark: bool, oled_black: bool, accent: u32) -> SysColorPalette {
    if oled_black {
        SysColorPalette {
            window_bg: Some(0x00_0000),
            window_text: Some(0xFF_FFFF),
            menu_bg: Some(0x0A_0A0A),
            menu_text: Some(0xFF_FFFF),
            btn_face: Some(0x12_1212),
            btn_text: Some(0xFF_FFFF),
            highlight: Some(accent),
            highlight_text: Some(0xFF_FFFF),
        }
    } else if dark {
        SysColorPalette {
            window_bg: Some(0x1E_1E1E),
            window_text: Some(0xF0_F0F0),
            menu_bg: Some(0x24_2424),
            menu_text: Some(0xF0_F0F0),
            btn_face: Some(0x2B_2B2B),
            btn_text: Some(0xF0_F0F0),
            highlight: Some(accent),
            highlight_text: Some(0xFF_FFFF),
        }
    } else {
        SysColorPalette {
            window_bg: Some(0xFF_FFFF),
            window_text: Some(0x00_0000),
            menu_bg: Some(0xF9_F9F9),
            menu_text: Some(0x00_0000),
            btn_face: Some(0xF0_F0F0),
            btn_text: Some(0x00_0000),
            highlight: Some(accent),
            highlight_text: Some(0xFF_FFFF),
        }
    }
}

/// Captures the current Windows theme, dark mode, accent, classic colours, and wallpaper values.
pub fn capture_backup() -> ThemeBackup {
    let mut sys_colors = BTreeMap::new();
    for (_, name) in SYS_COLOR_KEYS {
        if let Some(v) = read_hkcu_string(KEY_COLORS, name) {
            sys_colors.insert(name.to_string(), v);
        }
    }
    ThemeBackup {
        theme_path: current_windows_theme().unwrap_or_default(),
        apps_light: read_hkcu_u32(KEY_PERSONALIZE, "AppsUseLightTheme").unwrap_or(1),
        system_light: read_hkcu_u32(KEY_PERSONALIZE, "SystemUsesLightTheme").unwrap_or(1),
        accent_color: read_hkcu_u32(KEY_DWM, "AccentColor"),
        color_prevalence: read_hkcu_u32(KEY_DWM, "ColorPrevalence"),
        wallpaper: read_hkcu_string(KEY_DESKTOP, "Wallpaper"),
        wallpaper_style: read_hkcu_string(KEY_DESKTOP, "WallpaperStyle"),
        tile_wallpaper: read_hkcu_string(KEY_DESKTOP, "TileWallpaper"),
        sys_colors,
    }
}

/// Saves a backup JSON file once (never overwrites an existing backup).
pub fn save_backup_if_missing(backup_path: &Path) -> anyhow::Result<()> {
    if backup_path.exists() {
        return Ok(());
    }
    if let Some(parent) = backup_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let b = capture_backup();
    std::fs::write(backup_path, serde_json::to_string_pretty(&b)?)?;
    Ok(())
}

/// Restores a previously saved `ThemeBackup` JSON file.
pub fn restore_backup(backup_path: &Path) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(backup_path).context("read theme backup")?;
    let b: ThemeBackup = serde_json::from_str(&raw).context("parse theme backup")?;
    if !b.theme_path.is_empty() && Path::new(&b.theme_path).exists() {
        let scratch = backup_path.parent().unwrap_or_else(|| Path::new("."));
        let _ = apply_windows_theme(Path::new(&b.theme_path), true, scratch);
    }
    write_hkcu_u32(KEY_PERSONALIZE, "AppsUseLightTheme", b.apps_light)?;
    write_hkcu_u32(KEY_PERSONALIZE, "SystemUsesLightTheme", b.system_light)?;
    if let Some(abgr) = b.accent_color {
        let rgb = ((abgr & 0xFF) << 16) | (abgr & 0xFF00) | ((abgr >> 16) & 0xFF);
        let _ = apply_accent(rgb, b.color_prevalence.unwrap_or(0) != 0);
    }
    if !b.sys_colors.is_empty() {
        let mut ids = Vec::new();
        let mut vals = Vec::new();
        for (id, name) in SYS_COLOR_KEYS {
            if let Some(val) = b.sys_colors.get(name) {
                let _ = write_hkcu_string(KEY_COLORS, name, val);
                let parts: Vec<u32> = val.split_whitespace().filter_map(|s| s.parse().ok()).collect();
                if parts.len() == 3 {
                    ids.push(id);
                    vals.push(COLORREF((parts[2] << 16) | (parts[1] << 8) | parts[0]));
                }
            }
        }
        if !ids.is_empty() {
            unsafe {
                let _ = SetSysColors(ids.len() as i32, ids.as_ptr(), vals.as_ptr());
                let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SYSCOLORCHANGE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 500, None);
            }
        }
    }
    broadcast_immersive_color_set();
    Ok(())
}

fn broadcast_immersive_color_set() {
    let wide = crate::wide::wide("ImmersiveColorSet");
    unsafe {
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(wide.as_ptr() as isize), SMTO_ABORTIFHUNG, 500, None);
    }
}

/// Sets Windows `AppsUseLightTheme` and `SystemUsesLightTheme` and notifies running apps.
pub fn apply_dark_mode(dark: bool) -> anyhow::Result<()> {
    let val = if dark { 0 } else { 1 };
    write_hkcu_u32(KEY_PERSONALIZE, "AppsUseLightTheme", val)?;
    write_hkcu_u32(KEY_PERSONALIZE, "SystemUsesLightTheme", val)?;
    broadcast_immersive_color_set();
    Ok(())
}

/// Builds the 32-byte `AccentPalette` registry blob (8 RGBA quadruples) from a `0xRRGGBB` colour.
pub fn accent_palette_bytes(rgb: u32) -> [u8; 32] {
    let pal = crate::accent::from_color(rgb);
    let mut out = [0u8; 32];
    for (i, &c) in pal.shades.iter().enumerate() {
        out[i * 4] = ((c >> 16) & 0xFF) as u8;
        out[i * 4 + 1] = ((c >> 8) & 0xFF) as u8;
        out[i * 4 + 2] = (c & 0xFF) as u8;
        out[i * 4 + 3] = 0;
    }
    let base = pal.base();
    out[28] = ((base >> 16) & 0xFF) as u8;
    out[29] = ((base >> 8) & 0xFF) as u8;
    out[30] = (base & 0xFF) as u8;
    out[31] = 0;
    out
}

/// Syncs Windows's accent colour, 8-shade palette, and titlebar/border colouring (`ColorPrevalence`).
pub fn apply_accent(rgb: u32, titlebars: bool) -> anyhow::Result<()> {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    let abgr = 0xFF00_0000 | (b << 16) | (g << 8) | r;
    let dwm_argb = 0xC400_0000 | (r << 16) | (g << 8) | b;
    let pal = accent_palette_bytes(rgb);

    write_hkcu_bytes(KEY_EXPLORER_ACCENT, "AccentPalette", &pal)?;
    write_hkcu_u32(KEY_EXPLORER_ACCENT, "AccentColorMenu", abgr)?;
    write_hkcu_u32(KEY_EXPLORER_ACCENT, "StartColorMenu", abgr)?;

    write_hkcu_u32(KEY_DWM, "AccentColor", abgr)?;
    write_hkcu_u32(KEY_DWM, "ColorizationColor", dwm_argb)?;
    write_hkcu_u32(KEY_DWM, "ColorizationAfterglow", dwm_argb)?;
    write_hkcu_u32(KEY_DWM, "ColorPrevalence", u32::from(titlebars))?;

    unsafe {
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_DWMCOLORIZATIONCOLORCHANGED, WPARAM(dwm_argb as usize), LPARAM(1), SMTO_ABORTIFHUNG, 500, None);
    }
    broadcast_immersive_color_set();
    Ok(())
}

/// Updates `DWM\ColorPrevalence` (titlebars & borders) using the existing system accent when no override is set.
pub fn apply_titlebar_prevalence(titlebars: bool) -> anyhow::Result<()> {
    let rgb = crate::accent::system_palette()
        .map(|p| p.base())
        .or_else(|| {
            read_hkcu_u32(KEY_DWM, "AccentColor").map(|abgr| ((abgr & 0xFF) << 16) | (abgr & 0xFF00) | ((abgr >> 16) & 0xFF))
        })
        .unwrap_or(crate::accent::DEFAULT_ACCENT);
    apply_accent(rgb, titlebars)
}

/// Pushes a full classic Win32 `SysColorPalette` (`SetSysColors` + `HKCU\Control Panel\Colors` + `WM_SYSCOLORCHANGE`).
pub fn apply_sys_color_palette(p: &SysColorPalette) -> anyhow::Result<()> {
    let mut ids = Vec::new();
    let mut vals = Vec::new();
    let entries = [
        (COLOR_WINDOW, "Window", p.window_bg),
        (COLOR_WINDOWTEXT, "WindowText", p.window_text),
        (COLOR_MENU, "Menu", p.menu_bg),
        (COLOR_MENUTEXT, "MenuText", p.menu_text),
        (COLOR_BTNFACE, "ButtonFace", p.btn_face),
        (COLOR_BTNTEXT, "ButtonText", p.btn_text),
        (COLOR_HIGHLIGHT, "Hilight", p.highlight),
        (COLOR_HIGHLIGHTTEXT, "HilightText", p.highlight_text),
    ];
    for (id, reg_name, maybe_rgb) in entries {
        if let Some(rgb) = maybe_rgb {
            let r = (rgb >> 16) & 0xFF;
            let g = (rgb >> 8) & 0xFF;
            let b = rgb & 0xFF;
            let colorref = COLORREF((b << 16) | (g << 8) | r);
            ids.push(id.0);
            vals.push(colorref);
            write_hkcu_string(KEY_COLORS, reg_name, &format!("{r} {g} {b}"))?;
        }
    }
    if !ids.is_empty() {
        unsafe {
            let _ = SetSysColors(ids.len() as i32, ids.as_ptr(), vals.as_ptr());
            let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SYSCOLORCHANGE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 500, None);
        }
    }
    Ok(())
}

/// Pushes classic Win32 system colours (`SetSysColors` + `HKCU\Control Panel\Colors`).
pub fn apply_sys_colors(window_bg: Option<u32>, window_text: Option<u32>, highlight: Option<u32>, highlight_text: Option<u32>) -> anyhow::Result<()> {
    apply_sys_color_palette(&SysColorPalette {
        window_bg,
        window_text,
        menu_bg: None,
        menu_text: None,
        btn_face: None,
        btn_text: None,
        highlight,
        highlight_text,
    })
}

/// Rewrites a `.theme` file's `[Control Panel\Desktop]` wallpaper keys and strips `[Slideshow]` so applying it keeps the user's wallpaper.
pub fn rewrite_theme_preserving_wallpaper(theme_text: &str, source_dir: Option<&Path>, wallpaper: &str, style: &str, tile: &str) -> String {
    let mut out = String::with_capacity(theme_text.len() + 128);
    let mut section = String::new();
    let mut saw_desktop = false;
    let mut wrote_wp = false;
    let mut wrote_style = false;
    let mut wrote_tile = false;

    let flush_desktop = |out: &mut String, wrote_wp: &mut bool, wrote_style: &mut bool, wrote_tile: &mut bool| {
        if !*wrote_wp {
            out.push_str(&format!("Wallpaper={wallpaper}\r\n"));
            *wrote_wp = true;
        }
        if !*wrote_style {
            out.push_str(&format!("WallpaperStyle={style}\r\n"));
            *wrote_style = true;
        }
        if !*wrote_tile {
            out.push_str(&format!("TileWallpaper={tile}\r\n"));
            *wrote_tile = true;
        }
    };

    for raw in theme_text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if section.eq_ignore_ascii_case("[Control Panel\\Desktop]") {
                flush_desktop(&mut out, &mut wrote_wp, &mut wrote_style, &mut wrote_tile);
            }
            section = trimmed.to_string();
            if section.eq_ignore_ascii_case("[Slideshow]") {
                continue;
            }
            if section.eq_ignore_ascii_case("[Control Panel\\Desktop]") {
                saw_desktop = true;
            }
            out.push_str(line);
            out.push_str("\r\n");
            continue;
        }
        if section.eq_ignore_ascii_case("[Slideshow]") {
            continue;
        }
        if section.eq_ignore_ascii_case("[Control Panel\\Desktop]") && let Some((k, _)) = trimmed.split_once('=') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "wallpaper" {
                out.push_str(&format!("Wallpaper={wallpaper}\r\n"));
                wrote_wp = true;
                continue;
            }
            if kl == "wallpaperstyle" {
                out.push_str(&format!("WallpaperStyle={style}\r\n"));
                wrote_style = true;
                continue;
            }
            if kl == "tilewallpaper" {
                out.push_str(&format!("TileWallpaper={tile}\r\n"));
                wrote_tile = true;
                continue;
            }
        }
        if section.eq_ignore_ascii_case("[VisualStyles]")
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("Path")
            && let Some(dir) = source_dir
        {
            let v = v.trim();
            if !v.contains('%') && Path::new(v).is_relative() {
                let abs = dir.join(v);
                out.push_str(&format!("Path={}\r\n", abs.display()));
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if section.eq_ignore_ascii_case("[Control Panel\\Desktop]") {
        flush_desktop(&mut out, &mut wrote_wp, &mut wrote_style, &mut wrote_tile);
    }
    if !saw_desktop {
        out.push_str("[Control Panel\\Desktop]\r\n");
        flush_desktop(&mut out, &mut wrote_wp, &mut wrote_style, &mut wrote_tile);
    }
    out
}

unsafe fn apply_via_itheme_manager(theme_path: &Path) -> anyhow::Result<()> {
    let hr_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let need_uninit = hr_init.is_ok();
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _guard = Guard(need_uninit);

    let mgr: windows::core::IUnknown = unsafe { CoCreateInstance(&CLSID_THEME_MANAGER, None, CLSCTX_INPROC_SERVER) }.context("CoCreateInstance(ThemeManager)")?;
    let mut iface_ptr: *mut c_void = std::ptr::null_mut();
    unsafe { mgr.query(&IID_ITHEME_MANAGER, &mut iface_ptr) }.ok().context("QueryInterface(IThemeManager)")?;
    if iface_ptr.is_null() {
        anyhow::bail!("IThemeManager pointer is null");
    }
    struct ReleaseGuard(*mut c_void);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            unsafe {
                let vtbl = *(self.0 as *const *const usize);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
                release(self.0);
            }
        }
    }
    let _rel = ReleaseGuard(iface_ptr);
    let raw_bstr = BSTR::from(theme_path.to_string_lossy().as_ref()).into_raw() as *mut u16;
    let hr: HRESULT = unsafe {
        let vtbl = *(iface_ptr as *const *const usize);
        let apply_theme: unsafe extern "system" fn(*mut c_void, *mut u16) -> HRESULT = std::mem::transmute(*vtbl.add(4));
        apply_theme(iface_ptr, raw_bstr)
    };
    let _ = unsafe { BSTR::from_raw(raw_bstr) };
    hr.ok().context("IThemeManager::ApplyTheme")?;
    Ok(())
}

/// Applies a `.theme` file silently (with optional wallpaper preservation).
pub fn apply_windows_theme(path: &Path, keep_wallpaper: bool, scratch_dir: &Path) -> anyhow::Result<()> {
    let target = if keep_wallpaper {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let wp = read_hkcu_string(KEY_DESKTOP, "Wallpaper").unwrap_or_default();
        let style = read_hkcu_string(KEY_DESKTOP, "WallpaperStyle").unwrap_or_else(|| "10".into());
        let tile = read_hkcu_string(KEY_DESKTOP, "TileWallpaper").unwrap_or_else(|| "0".into());
        let rewritten = rewrite_theme_preserving_wallpaper(&text, path.parent(), &wp, &style, &tile);
        std::fs::create_dir_all(scratch_dir)?;
        let tmp = scratch_dir.join("rustyfiles-applied.theme");
        std::fs::write(&tmp, rewritten)?;
        tmp
    } else {
        path.to_path_buf()
    };

    if unsafe { apply_via_itheme_manager(&target) }.is_ok() {
        return Ok(());
    }
    let status = std::process::Command::new("rundll32.exe")
        .arg("themecpl.dll,OpenThemeAction")
        .arg(&target)
        .status()
        .context("launch rundll32 OpenThemeAction")?;
    if !status.success() {
        anyhow::bail!("OpenThemeAction exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_palette_packs_eight_rgba_quadruples() {
        let bytes = accent_palette_bytes(0x33_66_99);
        assert_eq!(&bytes[12..16], &[0x33, 0x66, 0x99, 0]);
        assert_eq!(&bytes[28..32], &[0x33, 0x66, 0x99, 0]);
    }

    #[test]
    fn rewrite_theme_preserves_wallpaper_strips_slideshow_and_resolves_relative_msstyles() {
        let src = "[Theme]\r\nDisplayName=Crystal\r\n[Control Panel\\Desktop]\r\nWallpaper=C:\\old.jpg\r\nWallpaperStyle=10\r\nTileWallpaper=0\r\n[Slideshow]\r\nInterval=1000\r\n[VisualStyles]\r\nPath=Crystal\\Crystal.msstyles\r\n";
        let out = rewrite_theme_preserving_wallpaper(src, Some(Path::new(r"C:\Windows\Resources\Themes")), r"D:\wall.png", "22", "0");
        assert!(out.contains("Wallpaper=D:\\wall.png"));
        assert!(out.contains("WallpaperStyle=22"));
        assert!(!out.contains("[Slideshow]"));
        assert!(!out.contains("Interval=1000"));
        assert!(out.contains(r"Path=C:\Windows\Resources\Themes\Crystal\Crystal.msstyles"));
    }

    #[test]
    fn list_windows_themes_finds_installed_themes_and_backup_round_trips() {
        let themes = list_windows_themes();
        assert!(!themes.is_empty(), "expected installed .theme files in Windows");
        let b = ThemeBackup {
            theme_path: r"C:\Windows\Resources\Themes\aero.theme".into(),
            apps_light: 0,
            system_light: 0,
            accent_color: Some(0xFF336699),
            color_prevalence: Some(1),
            wallpaper: Some(r"D:\wall.png".into()),
            wallpaper_style: Some("22".into()),
            tile_wallpaper: Some("0".into()),
            sys_colors: BTreeMap::from([("Window".into(), "30 30 30".into())]),
        };
        let back: ThemeBackup = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
        assert_eq!(b, back);
    }

    #[test]
    fn sys_colors_for_mode_produces_distinct_light_dark_and_oled_palettes() {
        let light = sys_colors_for_mode(false, false, 0x0078D4);
        let dark = sys_colors_for_mode(true, false, 0x0078D4);
        let oled = sys_colors_for_mode(true, true, 0xFF6A1A);
        assert_eq!(light.window_bg, Some(0xFFFFFF));
        assert_eq!(dark.window_bg, Some(0x1E1E1E));
        assert_eq!(oled.window_bg, Some(0x000000));
        assert_eq!(oled.highlight, Some(0xFF6A1A));
    }
}
