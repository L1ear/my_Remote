//! Windows Parsec 虚拟显示器驱动（WHQL 官方签名）一键下载验签安装与卸载助手。

use anyhow::Result;

#[cfg(windows)]
mod imp {
    use anyhow::{bail, Context, Result};
    use my_remote_media::win_vdd::{
        self, VirtualDisplayDriverStatus, PARSEC_VDD_DOWNLOAD_URL, PARSEC_VDD_EXPECTED_SHA256,
    };
    use sha2::{Digest, Sha256};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_VALUE_TYPE,
    };
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn run_elevated_and_wait(exe: &Path, args: &str, timeout_ms: u32) -> Result<()> {
        if crate::engine::is_process_elevated() {
            let status = std::process::Command::new(exe)
                .args(args.split_whitespace())
                .status()
                .with_context(|| format!("启动安装程序失败: {}", exe.display()))?;
            anyhow::ensure!(status.success(), "安装程序返回失败退出码: {:?}", status.code());
            return Ok(());
        }

        let verb_w = to_wide("runas");
        let file_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let params_w = to_wide(args);
        let dir_w: Option<Vec<u16>> = exe
            .parent()
            .map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            lpDirectory: dir_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        unsafe {
            ShellExecuteExW(&mut sei).context("管理员授权已取消或提权启动失败")?;
            if !sei.hProcess.is_invalid() {
                let wait = if timeout_ms == 0 { INFINITE } else { timeout_ms };
                let _ = WaitForSingleObject(sei.hProcess, wait);
                let mut exit_code = 0u32;
                let got_code = GetExitCodeProcess(sei.hProcess, &mut exit_code).is_ok();
                let _ = CloseHandle(sei.hProcess);
                if got_code && exit_code != 0 && exit_code != 259 {
                    bail!("安装程序执行异常 (exit_code={exit_code})");
                }
            }
        }
        Ok(())
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for b in digest {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    pub async fn install_driver() -> Result<u32> {
        if let VirtualDisplayDriverStatus::Ready { minor_version } = win_vdd::query_driver_status() {
            return Ok(minor_version);
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .user_agent(format!("Lucidesk/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("创建 HTTP 客户端失败")?;

        let resp = client
            .get(PARSEC_VDD_DOWNLOAD_URL)
            .send()
            .await
            .context("下载 Parsec 官方虚拟显示器驱动失败（请检查网络连接）")?;
        if !resp.status().is_success() {
            bail!("下载 Parsec 虚拟显示器驱动返回异常状态码: {}", resp.status());
        }
        let bytes = resp
            .bytes()
            .await
            .context("读取 Parsec 虚拟显示器驱动安装包失败")?;

        let actual_sha = sha256_hex(&bytes);
        anyhow::ensure!(
            actual_sha.eq_ignore_ascii_case(PARSEC_VDD_EXPECTED_SHA256),
            "虚拟显示器驱动安装包 SHA-256 校验不匹配（期望 {PARSEC_VDD_EXPECTED_SHA256}，实际 {actual_sha}）"
        );

        let stage_dir = std::env::temp_dir().join("lucidesk-vdd");
        std::fs::create_dir_all(&stage_dir).context("创建临时安装目录失败")?;
        let installer_path = stage_dir.join("parsec-vdd-0.45.0.0.exe");
        std::fs::write(&installer_path, &bytes).context("写入临时驱动安装包失败")?;

        let run_path = installer_path.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<u32> {
            run_elevated_and_wait(&run_path, "/S", 60_000)?;
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                if let VirtualDisplayDriverStatus::Ready { minor_version } =
                    win_vdd::query_driver_status()
                {
                    return Ok(minor_version);
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            bail!("驱动安装程序已退出但未检测到就绪设备接口，若系统提示重启请重启后再试")
        })
        .await?;

        let _ = std::fs::remove_file(&installer_path);
        res
    }

    fn read_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
        let name_w = to_wide(name);
        unsafe {
            let mut reg_type = REG_VALUE_TYPE(0);
            let mut size = 0u32;
            if RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut reg_type),
                None,
                Some(&mut size),
            )
            .is_err()
                || size < 2
            {
                return None;
            }
            let mut buf = vec![0u16; (size as usize).div_ceil(2)];
            if RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut size),
            )
            .is_err()
            {
                return None;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..len]))
        }
    }

    fn find_parsec_vdd_uninstaller() -> Option<PathBuf> {
        for root_subkey in [
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ] {
            let root_w = to_wide(root_subkey);
            unsafe {
                let mut hroot = HKEY::default();
                if RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(root_w.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut hroot,
                )
                .is_err()
                {
                    continue;
                }
                let mut idx = 0u32;
                loop {
                    let mut name_buf = [0u16; 256];
                    let mut name_len = name_buf.len() as u32;
                    let status = RegEnumKeyExW(
                        hroot,
                        idx,
                        Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                        &mut name_len,
                        None,
                        None,
                        None,
                        None,
                    );
                    if status == ERROR_NO_MORE_ITEMS || status.is_err() {
                        break;
                    }
                    idx += 1;
                    let mut hsub = HKEY::default();
                    if RegOpenKeyExW(
                        hroot,
                        PCWSTR(name_buf.as_ptr()),
                        Some(0),
                        KEY_READ,
                        &mut hsub,
                    )
                    .is_ok()
                    {
                        let disp = read_reg_sz(hsub, "DisplayName").unwrap_or_default();
                        let uninst = read_reg_sz(hsub, "UninstallString");
                        let _ = RegCloseKey(hsub);
                        if disp.to_ascii_lowercase().contains("parsec virtual display") {
                            if let Some(raw) = uninst {
                                let trimmed = raw.trim().trim_matches('"');
                                let candidate = PathBuf::from(trimmed);
                                if candidate.is_file() {
                                    let _ = RegCloseKey(hroot);
                                    return Some(candidate);
                                }
                            }
                        }
                    }
                }
                let _ = RegCloseKey(hroot);
            }
        }
        for fallback in [
            r"C:\Program Files\Parsec\vdd\uninstall.exe",
            r"C:\Program Files (x86)\Parsec\vdd\uninstall.exe",
            r"C:\Program Files\Parsec Virtual Display Driver\uninstall.exe",
        ] {
            let p = PathBuf::from(fallback);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    pub async fn uninstall_driver() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
            if !win_vdd::query_driver_status().is_ready() {
                return Ok(());
            }
            let Some(uninstaller) = find_parsec_vdd_uninstaller() else {
                bail!("未找到 Parsec 虚拟显示器驱动的卸载程序，请通过 Windows「已安装的应用」或设备管理器卸载 Parsec Virtual Display Adapter");
            };
            run_elevated_and_wait(&uninstaller, "/S", 60_000)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if !win_vdd::query_driver_status().is_ready() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            Ok(())
        })
        .await?
    }
}

#[cfg(not(windows))]
mod imp {
    use anyhow::{bail, Result};

    pub async fn install_driver() -> Result<u32> {
        bail!("仅 Windows 平台支持安装 Parsec 虚拟显示器驱动")
    }

    pub async fn uninstall_driver() -> Result<()> {
        bail!("仅 Windows 平台支持卸载 Parsec 虚拟显示器驱动")
    }
}

pub async fn install_driver() -> Result<u32> {
    imp::install_driver().await
}

pub async fn uninstall_driver() -> Result<()> {
    imp::uninstall_driver().await
}
