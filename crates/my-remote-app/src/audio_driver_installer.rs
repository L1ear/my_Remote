//! 跨平台虚拟麦克风驱动（Windows VB-Cable / macOS BlackHole / Linux PulseAudio）一键检测与安装助手。

use anyhow::Result;

#[cfg(windows)]
mod imp {
    use anyhow::{bail, Context, Result};
    use my_remote_media::audio::probe_host_audio_capabilities;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const VB_CABLE_DOWNLOAD_URL: &str =
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip";
    const VB_CABLE_HOMEPAGE_URL: &str = "https://vb-audio.com/Cable/";

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn run_elevated_and_wait(exe: &Path, args: &str, timeout_ms: u32) -> Result<u32> {
        if crate::engine::is_process_elevated() {
            let status = std::process::Command::new(exe)
                .args(args.split_whitespace())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .with_context(|| format!("启动安装程序失败: {}", exe.display()))?;
            return Ok(status.code().unwrap_or(0) as u32);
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
            let mut exit_code = 0u32;
            if !sei.hProcess.is_invalid() {
                let wait = if timeout_ms == 0 { INFINITE } else { timeout_ms };
                let _ = WaitForSingleObject(sei.hProcess, wait);
                let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
                let _ = CloseHandle(sei.hProcess);
            }
            Ok(exit_code)
        }
    }

    fn find_vbcable_setup(root: &Path) -> Option<PathBuf> {
        let direct = root.join("VBCABLE_Setup_x64.exe");
        if direct.is_file() {
            return Some(direct);
        }
        let entries = std::fs::read_dir(root).ok()?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("VBCABLE_Setup_x64.exe"))
            {
                return Some(p);
            }
            if p.is_dir() {
                if let Some(found) = find_vbcable_setup(&p) {
                    return Some(found);
                }
            }
        }
        None
    }

    pub async fn install_virtual_mic_driver() -> Result<String> {
        let caps = tokio::task::spawn_blocking(probe_host_audio_capabilities).await?;
        if caps.virtual_mic_ready {
            let name = caps
                .virtual_mic_device_name
                .unwrap_or_else(|| "虚拟音频线缆".to_string());
            return Ok(format!("虚拟麦克风驱动已就绪 ({name})"));
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .user_agent(format!("Lucidesk/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("创建 HTTP 客户端失败")?;

        let resp = client.get(VB_CABLE_DOWNLOAD_URL).send().await.with_context(|| {
            format!("下载 VB-Cable 驱动失败（可手动访问 {VB_CABLE_HOMEPAGE_URL} 下载安装）")
        })?;
        if !resp.status().is_success() {
            bail!(
                "下载 VB-Cable 驱动返回状态码 {}（请访问 {VB_CABLE_HOMEPAGE_URL} 手动安装）",
                resp.status()
            );
        }
        let bytes = resp.bytes().await.context("读取 VB-Cable 安装包失败")?;
        anyhow::ensure!(bytes.len() > 100_000, "下载的 VB-Cable 安装包不完整");

        let stage_dir = std::env::temp_dir().join("lucidesk-vbcable");
        let _ = std::fs::remove_dir_all(&stage_dir);
        std::fs::create_dir_all(&stage_dir).context("创建临时解压目录失败")?;
        let zip_path = stage_dir.join("VBCABLE_Driver_Pack.zip");
        std::fs::write(&zip_path, &bytes).context("写入临时安装包失败")?;

        let extract_dir = stage_dir.join("extracted");
        let zip_for_ps = zip_path.clone();
        let ext_for_ps = extract_dir.clone();

        let res = tokio::task::spawn_blocking(move || -> Result<String> {
            let ps_cmd = format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                zip_for_ps.display().to_string().replace('\'', "''"),
                ext_for_ps.display().to_string().replace('\'', "''")
            );
            let out = std::process::Command::new("powershell")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .context("调用 PowerShell 解压 VB-Cable 驱动包失败")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                bail!("解压 VB-Cable 驱动包失败: {}", err.trim());
            }

            let setup_exe = find_vbcable_setup(&ext_for_ps)
                .context("解压后的驱动包中未找到 VBCABLE_Setup_x64.exe")?;

            let code = run_elevated_and_wait(&setup_exe, "-i -h", 60_000)?;
            // VB-Cable 安装程序常见返回码：0 成功，3010 成功但建议重启
            if code != 0 && code != 3010 && code != 259 {
                tracing::warn!("VBCABLE_Setup_x64.exe 退出码: {code}");
            }

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let caps = probe_host_audio_capabilities();
                if caps.virtual_mic_ready {
                    let name = caps
                        .virtual_mic_device_name
                        .unwrap_or_else(|| "CABLE Input".to_string());
                    return Ok(format!(
                        "VB-Cable 虚拟麦克风驱动安装成功 ({name})，在远端语音应用中选择「CABLE Output」即可"
                    ));
                }
                std::thread::sleep(Duration::from_millis(350));
            }
            Ok("VB-Cable 驱动安装程序已执行，若未立即出现设备请重启电脑或重启 Windows Audio 服务后生效".to_string())
        })
        .await?;

        let _ = std::fs::remove_dir_all(&stage_dir);
        res
    }
}

#[cfg(not(windows))]
mod imp {
    use anyhow::{bail, Result};
    use my_remote_media::audio::probe_host_audio_capabilities;

    pub async fn install_virtual_mic_driver() -> Result<String> {
        let caps = tokio::task::spawn_blocking(probe_host_audio_capabilities).await?;
        if caps.virtual_mic_ready {
            let name = caps
                .virtual_mic_device_name
                .unwrap_or_else(|| "虚拟麦克风".to_string());
            return Ok(format!("当前系统虚拟麦克风已就绪 ({name})，无需额外安装"));
        }
        #[cfg(target_os = "macos")]
        {
            bail!("macOS 请运行 `brew install blackhole-2ch` 安装 BlackHole 虚拟音频驱动后重启生效")
        }
        #[cfg(target_os = "linux")]
        {
            bail!("Linux 请安装 `pulseaudio-utils`（提供 pactl、pacat 和 parec）以自动启用原生虚拟麦克风")
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            bail!("当前操作系统暂不支持虚拟麦克风驱动安装")
        }
    }
}

pub async fn install_virtual_mic_driver() -> Result<String> {
    imp::install_virtual_mic_driver().await
}
