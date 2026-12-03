use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND},
        System::Registry::*,
        UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
    },
    core::{PCWSTR, w},
};

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: The registry handle was opened by this module and is closed once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

pub fn autostart(enabled: bool, config_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let executable = std::env::current_exe()?;
    let command = if enabled {
        Some(startup_command(&executable, config_path)?)
    } else {
        None
    };
    // SAFETY: Only the current user's MediaFlyout value is written or deleted.
    // Buffers are UTF-16 with terminating nulls and sizes are supplied in bytes.
    unsafe {
        if !enabled {
            // A custom test/profile configuration must not remove another
            // installation's startup entry. Only manage the entry for this file.
            let Some(existing) = startup_entry() else {
                return Ok(());
            };
            let suffix = format!(" --config \"{}\"", config_path.display());
            if !existing.to_lowercase().ends_with(&suffix.to_lowercase()) {
                return Ok(());
            }
        }
        let mut raw = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut raw,
            None,
        );
        status.ok()?;
        let key = Key(raw);
        if let Some(command) = command {
            let data = wide(OsStr::new(&command));
            let bytes = std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2);
            RegSetValueExW(key.0, w!("MediaFlyout"), Some(0), REG_SZ, Some(bytes)).ok()?;
        } else {
            let status = RegDeleteValueW(key.0, w!("MediaFlyout"));
            if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
                status.ok()?;
            }
        }
    }
    Ok(())
}

fn startup_entry() -> Option<String> {
    let mut value = [0u16; 1024];
    let mut bytes = std::mem::size_of_val(&value) as u32;
    // SAFETY: value is a writable UTF-16 buffer with its size supplied in bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            w!("MediaFlyout"),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS).then(|| {
        let length = value.iter().position(|&c| c == 0).unwrap_or(value.len());
        String::from_utf16_lossy(&value[..length])
    })
}

// Older versions registered a config-only command. Recognize it before the
// first settings application migrates the Run value to the explicit flag.
pub fn is_legacy_startup(config: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let legacy = format!("\"{}\" --config \"{}\"", exe.display(), config.display());
    startup_entry().is_some_and(|entry| entry.to_lowercase() == legacy.to_lowercase())
}

fn startup_command(executable: &Path, config: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let executable = executable
        .to_str()
        .ok_or("Executable path is not valid Unicode")?;
    let config = config
        .to_str()
        .ok_or("Settings path is not valid Unicode")?;
    if executable.contains(['"', '\r', '\n']) || config.contains(['"', '\r', '\n']) {
        return Err("Invalid startup path".into());
    }
    let command = format!("\"{executable}\" --startup --config \"{config}\"");
    if command.encode_utf16().count() > 259 {
        return Err("Startup command exceeds the Windows Run key's 260-character limit".into());
    }
    Ok(command)
}

fn personalize_value(name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut length = 4u32;
    // SAFETY: The DWORD output buffer is initialized and its byte length is exact.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut length),
        )
    };
    (result == ERROR_SUCCESS).then_some(value)
}

pub fn system_light_theme() -> bool {
    personalize_value(w!("AppsUseLightTheme")).is_some_and(|value| value != 0)
}

/// Whether Windows' "Transparency effects" personalization switch is on.
pub fn transparency_effects_enabled() -> bool {
    personalize_value(w!("EnableTransparency")).is_none_or(|value| value != 0)
}

/// Icon font for the UI: Segoe Fluent Icons where installed (Windows 11),
/// otherwise Segoe MDL2 Assets (Windows 10). Both use the same code points
/// for the glyphs the flyout draws.
pub fn icon_font() -> &'static str {
    static FONT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        icon_font_in(&Path::new(&windows).join("Fonts"))
    })
}

fn icon_font_in(fonts: &Path) -> &'static str {
    if fonts.join("SegoeIcons.ttf").is_file() {
        "Segoe Fluent Icons"
    } else {
        "Segoe MDL2 Assets"
    }
}

pub fn show_error(message: &str) {
    let message = wide(OsStr::new(message));
    // SAFETY: Both strings are null terminated and valid through the modal call.
    unsafe {
        MessageBoxW(
            Some(HWND::default()),
            PCWSTR(message.as_ptr()),
            w!("Media Flyout"),
            MB_ICONERROR | MB_OK,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn icon_font_prefers_fluent_icons_when_installed() {
        let fonts = std::env::temp_dir().join(format!("flyout-fonts-{}", std::process::id()));
        std::fs::create_dir_all(&fonts).unwrap();
        assert_eq!(icon_font_in(&fonts), "Segoe MDL2 Assets");
        std::fs::write(fonts.join("SegoeIcons.ttf"), b"").unwrap();
        assert_eq!(icon_font_in(&fonts), "Segoe Fluent Icons");
        std::fs::remove_dir_all(&fonts).unwrap();
    }

    #[test]
    fn startup_paths_are_quoted_and_bounded() {
        assert_eq!(
            startup_command(
                Path::new("C:\\Program Files\\Flyout.exe"),
                Path::new("C:\\My Settings\\config.toml")
            )
            .expect("command"),
            "\"C:\\Program Files\\Flyout.exe\" --startup --config \"C:\\My Settings\\config.toml\""
        );
        assert!(startup_command(Path::new("bad\"path.exe"), Path::new("config.toml")).is_err());
        assert!(startup_command(Path::new(&"x".repeat(260)), Path::new("config.toml")).is_err());
    }
}
