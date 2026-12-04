//! 跨平台 GUI 开机自动启动（登录系统后以 `--minimized` 静默驻留托盘）：
//! - **Windows**：读写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\my_Remote`（与 Inno Setup 安装包完全对齐）；
//! - **macOS**：读写 `~/Library/LaunchAgents/io.github.l1ear.my-remote.agent.plist`；
//! - **Linux**：读写 `$XDG_CONFIG_HOME/autostart/my-remote.desktop`（默认 `~/.config/autostart/my-remote.desktop`）。

use anyhow::Result;
use std::path::Path;

#[cfg_attr(not(windows), allow(dead_code))]
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg_attr(not(windows), allow(dead_code))]
pub const WINDOWS_RUN_VALUE_NAME: &str = "my_Remote";

#[cfg_attr(not(windows), allow(dead_code))]
pub fn format_windows_run_value(exe: &Path) -> String {
    format!("\"{}\" --minimized", exe.display())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn render_macos_launch_agent_plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.github.l1ear.my-remote.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--minimized</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
        exe = xml_escape(&exe.to_string_lossy())
    )
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn render_linux_autostart_desktop(exe: &Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Lucidesk (my_Remote)\n\
         Comment=Cross-platform 4:4:4 P2P Remote Desktop\n\
         Exec=\"{escaped}\" --minimized\n\
         Terminal=false\n\
         Hidden=false\n\
         NoDisplay=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(windows)]
mod imp {
    use super::{format_windows_run_value, WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME};
    use anyhow::{Context, Result};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ, REG_VALUE_TYPE,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    pub fn is_enabled() -> bool {
        let subkey = to_wide(WINDOWS_RUN_SUBKEY);
        let value = to_wide(WINDOWS_RUN_VALUE_NAME);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_READ,
                &mut hkey,
            )
            .is_err()
            {
                return false;
            }
            let mut reg_type = REG_VALUE_TYPE(0);
            let mut size = 0u32;
            let ok = RegQueryValueExW(
                hkey,
                PCWSTR(value.as_ptr()),
                None,
                Some(&mut reg_type),
                None,
                Some(&mut size),
            )
            .is_ok()
                && size > 2;
            let _ = RegCloseKey(hkey);
            ok
        }
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let subkey = to_wide(WINDOWS_RUN_SUBKEY);
        let value_name = to_wide(WINDOWS_RUN_VALUE_NAME);
        unsafe {
            let mut hkey = HKEY::default();
            let err = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            );
            if err.is_err() {
                anyhow::bail!("无法打开 Windows 自启注册表键: {err:?}");
            }

            let result = if enabled {
                let exe = std::env::current_exe().context("无法获取当前程序路径")?;
                let cmd = format_windows_run_value(&exe);
                let data_w = to_wide(&cmd);
                let bytes = std::slice::from_raw_parts(
                    data_w.as_ptr().cast::<u8>(),
                    data_w.len() * std::mem::size_of::<u16>(),
                );
                let status = RegSetValueExW(
                    hkey,
                    PCWSTR(value_name.as_ptr()),
                    Some(0),
                    REG_SZ,
                    Some(bytes),
                );
                if status.is_err() {
                    Err(anyhow::anyhow!("写入开机自启注册表项失败: {status:?}"))
                } else {
                    Ok(())
                }
            } else {
                let status = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
                if status.is_ok() || status == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("删除开机自启注册表项失败: {status:?}"))
                }
            };

            let _ = RegCloseKey(hkey);
            result
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::render_macos_launch_agent_plist;
    use anyhow::{Context, Result};
    use std::path::PathBuf;

    fn plist_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library/LaunchAgents/io.github.l1ear.my-remote.agent.plist")
        })
    }

    pub fn is_enabled() -> bool {
        plist_path().is_some_and(|p| p.is_file())
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let path = plist_path().context("无法解析 HOME 目录")?;
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let exe = std::env::current_exe().context("无法获取当前程序路径")?;
            std::fs::write(&path, render_macos_launch_agent_plist(&exe))?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::render_linux_autostart_desktop;
    use anyhow::{Context, Result};
    use std::path::PathBuf;

    fn desktop_entry_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("autostart").join("my-remote.desktop"))
    }

    pub fn is_enabled() -> bool {
        desktop_entry_path().is_some_and(|p| p.is_file())
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let path = desktop_entry_path().context("无法解析 XDG 自启目录")?;
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let exe = std::env::current_exe().context("无法获取当前程序路径")?;
            std::fs::write(&path, render_linux_autostart_desktop(&exe))?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}

pub fn is_enabled() -> bool {
    imp::is_enabled()
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    imp::set_enabled(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_autostart_entries_with_minimized_flag() {
        let win = format_windows_run_value(Path::new(r"C:\Program Files\my_Remote\my-remote-app.exe"));
        assert_eq!(win, r#""C:\Program Files\my_Remote\my-remote-app.exe" --minimized"#);

        let mac = render_macos_launch_agent_plist(Path::new("/Applications/my_Remote.app/Contents/MacOS/my-remote-app"));
        assert!(mac.contains("<string>--minimized</string>"));
        assert!(mac.contains("<key>RunAtLoad</key>"));

        let linux = render_linux_autostart_desktop(Path::new("/usr/bin/my-remote-app"));
        assert!(linux.contains("Exec=\"/usr/bin/my-remote-app\" --minimized"));
        assert!(linux.contains("X-GNOME-Autostart-enabled=true"));
    }
}
