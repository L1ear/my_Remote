//! Optional OpenSSH preflight for a pinned, already logged-in Linux desktop.
//! Profiles are provisioned locally. Never accept SSH parameters over IPC.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{net::IpAddr, path::PathBuf, process::Stdio, time::Duration};
use tokio::process::Command;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    user: String,
    identity: String,
    known_hosts: String,
    host_alias: String,
    #[serde(default)]
    workspace: bool,
}

fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['-', '.'])
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn directory() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".ssh"))
}

fn profile(ip: IpAddr) -> Option<PathBuf> {
    if !ip.is_ipv4() || ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(directory()?.join(format!("lucidesk-{ip}.json")))
}

pub(super) fn enabled(ip: IpAddr, assisted: bool, view_only: bool) -> bool {
    !assisted && !view_only && profile(ip).is_some_and(|p| p.is_file())
}

// Check the actual SSH peer against the Linux user's explicit opt-in. Never
// switch users, start a login session, or operate on the greeter.
const VERIFY: &str = r#"set -eu
test "$(uname -s)" = Linux
test "$(id -u)" != 0
test "$(cat "$HOME/.config/my_Remote/wayland-restore-peer")" = "${SSH_CONNECTION%% *}"
sid=$(loginctl show-seat seat0 -p ActiveSession --value)
case "$sid" in ''|*[!a-zA-Z0-9]*) exit 1;; esac
prop() { loginctl show-session "$sid" -p "$1" --value; }
"#;
const UNLOCK: &str = r#"
test "$(prop Class)" = user
test "$(prop User)" = "$(id -u)"
test "$(prop Type)" = wayland
test "$(prop Remote)" = no
test "$(prop Active)" = yes
if test "$(prop LockedHint)" = yes; then
  loginctl --no-ask-password unlock-session "$sid"
  for i in 1 2 3 4 5; do
    sleep 1
    test "$(prop LockedHint)" = no && break
  done
fi
test "$(prop LockedHint)" = no
test "$(loginctl show-seat seat0 -p ActiveSession --value)" = "$sid"
"#;

// Before QUIC, only provision the separate workspace when the greeter is
// active. Never unlock a physical desktop until transport is established.
pub(super) async fn run(ip: IpAddr, prepare: bool) -> Result<()> {
    let path = profile(ip).context("无法定位 SSH 设备配置")?;
    let dir = path.parent().unwrap();
    let p: Profile =
        serde_json::from_slice(&std::fs::read(&path)?).context("Linux 解锁配置格式不正确")?;
    if prepare && !p.workspace {
        return Ok(());
    }
    let action = match (prepare, p.workspace) {
        (true, _) => r#"if test "$(prop Class)" = greeter; then
    exec "$HOME/.local/libexec/lucidesk-workspace" prepare
fi
test "$(prop Class)" = user"#
            .to_string(),
        (false, true) => format!(
            r#"if test "$(prop Class)" = greeter; then
    exec "$HOME/.local/libexec/lucidesk-workspace" check
fi
{UNLOCK}"#
        ),
        _ => UNLOCK.to_string(),
    };
    ensure!(
        [&p.user, &p.identity, &p.known_hosts, &p.host_alias]
            .iter()
            .all(|s| safe_name(s)),
        "Linux 解锁配置只能引用 .ssh 下的文件名"
    );
    ensure!(
        dir.join(&p.identity).is_file() && dir.join(&p.known_hosts).is_file(),
        "缺少 Linux 解锁密钥或受信任主机文件"
    );
    #[cfg(windows)]
    let mut cmd = {
        let root = std::env::var_os("SystemRoot").context("Windows system directory")?;
        let mut c = Command::new(PathBuf::from(root).join("System32/OpenSSH/ssh.exe"));
        c.creation_flags(0x08000000);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new("/usr/bin/ssh");
    cmd.current_dir(dir)
        .args([
            "-F",
            "none",
            "-T",
            "-oBatchMode=yes",
            "-oIdentitiesOnly=yes",
            "-oPreferredAuthentications=publickey",
            "-oStrictHostKeyChecking=yes",
            "-oGlobalKnownHostsFile=none",
            "-oForwardAgent=no",
            "-oClearAllForwardings=yes",
            "-oConnectTimeout=5",
            "-oUpdateHostKeys=no",
        ])
        .arg(format!("-oHostKeyAlias={}", p.host_alias))
        .arg(format!("-oUserKnownHostsFile={}", p.known_hosts))
        .arg("-i")
        .arg(p.identity)
        .arg("-l")
        .arg(p.user)
        .arg(ip.to_string())
        .arg(format!("{VERIFY}{action}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(
        Duration::from_secs(if prepare { 30 } else { 12 }),
        cmd.status(),
    )
    .await
    .context("Linux 解锁超时")?
    .context("无法启动 OpenSSH 客户端")?;
    ensure!(
        status.success(),
        "Linux 解锁未完成，请核对 SSH 主机指纹、密钥、授权地址和登录状态"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_paths_and_ssh_options() {
        for s in [
            "..", ".hidden", "-o", "a/b", "a\\b", "a b", "%h", "a\nb", "",
        ] {
            assert!(!safe_name(s));
        }
        assert!(safe_name("known_hosts-dell.1"));
        let ip = "192.0.2.1".parse().unwrap();
        assert!(!enabled(ip, true, false));
        assert!(!enabled(ip, false, true));
        assert!(profile("127.0.0.1".parse().unwrap()).is_none());
    }
}
