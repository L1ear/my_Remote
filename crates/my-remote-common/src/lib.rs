//! 公共平台底座与安全原语：
//! - `path_guard`：跨平台相对路径穿越与 Windows 保留设备名（含 `CONIN$`/`CONOUT$`/`COM¹⁻³`/`LPT¹⁻³`）统一拦截；
//! - `atomic_vk`：无锁 256-bit 虚拟键状态位图；
//! - `atomic_file`：保留 ACL/权限的原子文件读写（杜绝原地截断导致配置损坏误杀远控会话）；
//! - `win_desktop`（Windows）：唯一的线程安全桌面 (`Default` ↔ `Winlogon`) 动态切换原语；
//! - `win_impersonate`（Windows）：唯一安全的同 Session 绑定 + 管理员降权 + `RevertToSelf` 强保护用户令牌模拟原语。

pub mod atomic_file;
pub mod atomic_vk;
pub mod path_guard;

#[cfg(windows)]
pub mod win_desktop;

#[cfg(windows)]
pub mod win_impersonate;
