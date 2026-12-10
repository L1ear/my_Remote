//! 统一的相对路径安全校验模块（剪贴板目录同步与文件传输共用）
//!
//! 彻底阻断：
//! - 目录穿越 (`..` / `.`)、绝对路径、反斜杠、盘符/ADS (`:`)、空字节与控制字符；
//! - 尾随空格或点号（Windows 路径规约会静默剥离尾随 `.` 与空格）；
//! - Windows 全部保留 DOS/控制台设备名（含 `CON`/`PRN`/`AUX`/`NUL`/`CLOCK$`/`CONIN$`/`CONOUT$`、
//!   `COM0..=COM9`、`LPT0..=LPT9` 以及 Unicode 上标变体 `COM¹`/`COM²`/`COM³`/`LPT¹`/`LPT²`/`LPT³`）。

use anyhow::{ensure, Result};
use std::path::PathBuf;

/// 校验并转换网络收到的相对路径分段，彻底阻断目录穿越、绝对路径、盘符、ADS 与保留设备名。
pub fn sanitize_relative_path(rel_path: &str) -> Result<PathBuf> {
    ensure!(
        !rel_path.is_empty() && rel_path.len() <= 1024,
        "非法相对路径长度"
    );
    ensure!(
        !rel_path.starts_with('/')
            && !rel_path.starts_with('\\')
            && !rel_path.contains('\0')
            && !rel_path.contains('\\')
            && !rel_path.contains(':'),
        "拒绝包含越界字符的相对路径: {rel_path}"
    );

    let mut clean = PathBuf::new();
    let mut depth = 0usize;
    for seg in rel_path.split('/') {
        validate_single_filename(seg)?;
        clean.push(seg);
        depth += 1;
        ensure!(depth <= 32, "目录嵌套层级过深");
    }
    ensure!(depth > 0, "空相对路径");
    Ok(clean)
}

/// 校验单个文件名或目录分段，拦截越界字符与全部 Windows 保留设备名（无论是否带扩展名）。
pub fn validate_single_filename(name: &str) -> Result<()> {
    let trimmed_dots_spaces = name.trim_end_matches(['.', ' ']);
    ensure!(
        !name.is_empty()
            && !trimmed_dots_spaces.is_empty()
            && name == trimmed_dots_spaces
            && name != "."
            && name != ".."
            && name.len() <= 255
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains(':')
            && !name.contains('\0')
            && !name.chars().any(char::is_control),
        "非法文件名分段: {name}"
    );

    ensure!(
        !is_windows_reserved_device_name(trimmed_dots_spaces),
        "拒绝系统保留设备文件名: {name}"
    );
    Ok(())
}

/// 判断给定文件名（可含扩展名或点前尾随空格）是否命中 Windows 保留设备名。
pub fn is_windows_reserved_device_name(name: &str) -> bool {
    // Windows 在匹配设备名时会忽略第一个 `.` 之后的扩展名以及点号之前的尾随空格（如 "CON .txt" -> CON）
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    if stem.is_empty() {
        return false;
    }

    // ASCII 大小写不敏感匹配常规设备名（保留非 ASCII 上标字符如 ¹²³）
    let stem_upper: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();

    matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CLOCK$"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00B9}"
            | "COM\u{00B2}"
            | "COM\u{00B3}"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00B9}"
            | "LPT\u{00B2}"
            | "LPT\u{00B3}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_relative_paths() {
        assert_eq!(
            sanitize_relative_path("report.pdf").unwrap(),
            PathBuf::from("report.pdf")
        );
        assert_eq!(
            sanitize_relative_path("docs/2026/spec_v2.md").unwrap(),
            PathBuf::from("docs").join("2026").join("spec_v2.md")
        );
        // 合法含设备名前缀但非完整设备名的普通文件应放行
        assert!(sanitize_relative_path("console.log").is_ok());
        assert!(sanitize_relative_path("com10.txt").is_ok());
        assert!(sanitize_relative_path("lpt10/data.bin").is_ok());
        assert!(sanitize_relative_path("null_value.json").is_ok());
    }

    #[test]
    fn blocks_traversal_ads_and_all_windows_reserved_device_names() {
        let bad_cases = [
            "",
            "/",
            "/etc/passwd",
            r"C:\Windows\win.ini",
            r"a\b",
            "../secret.txt",
            "a/../../b",
            "a/./b",
            "file.txt:stream",
            "trailing.",
            "trailing ",
            "bad\0name",
            "bad\nname",
            "CON",
            "con.txt",
            "CON .txt",
            "PRN",
            "AUX.log",
            "NUL",
            "CLOCK$",
            "CONIN$",
            "conin$.txt",
            "CONOUT$",
            "sub/conout$.log",
            "COM0",
            "COM1",
            "com9.bin",
            "LPT0",
            "LPT1.txt",
            "lpt9",
            "COM\u{00B9}",
            "com\u{00B2}.txt",
            "sub/COM\u{00B3} .dat",
            "LPT\u{00B9}",
            "lpt\u{00B2}.log",
            "LPT\u{00B3}",
        ];
        for bad in bad_cases {
            assert!(
                sanitize_relative_path(bad).is_err(),
                "expected sanitize_relative_path({bad:?}) to be rejected"
            );
        }
    }

    #[test]
    fn blocks_excessive_depth_and_length() {
        let deep = (0..33).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
        assert!(sanitize_relative_path(&deep).is_err());

        let max_ok = (0..32).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
        assert!(sanitize_relative_path(&max_ok).is_ok());

        let long_seg = "a".repeat(256);
        assert!(sanitize_relative_path(&long_seg).is_err());

        let long_path = format!("{}/{}/{}/{}/{}", "a".repeat(220), "b".repeat(220), "c".repeat(220), "d".repeat(220), "e".repeat(220));
        assert!(long_path.len() > 1024);
        assert!(sanitize_relative_path(&long_path).is_err());
    }
}
