//! 纯无锁 256-bit 虚拟键 (VK 0..=255) 原子状态位图（供键盘低级钩子与隐私屏保输入守卫共用）

use std::sync::atomic::{AtomicU64, Ordering};

/// 无锁 256-bit VK 状态位图（跨平台单元测试友好）
#[derive(Debug, Default)]
pub struct AtomicVkBitset([AtomicU64; 4]);

impl AtomicVkBitset {
    pub const fn new() -> Self {
        Self([
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
        ])
    }

    /// 置位指定 `vk` 并返回置位前的旧状态（`vk >= 256` 安全返回 `false`）
    #[inline]
    pub fn set_and_get_prev(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_or(bit, Ordering::Relaxed) & bit) != 0
    }

    /// 清除指定 `vk` 并返回清除前的旧状态（`vk >= 256` 安全返回 `false`）
    #[inline]
    pub fn clear_and_get_prev(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_and(!bit, Ordering::Relaxed) & bit) != 0
    }

    #[inline]
    pub fn contains(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].load(Ordering::Relaxed) & bit) != 0
    }

    #[inline]
    pub fn clear_all(&self) {
        for word in &self.0 {
            word.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|w| w.load(Ordering::Relaxed) == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitset_tracks_all_vk_boundaries_and_ignores_out_of_range() {
        let bs = AtomicVkBitset::new();
        assert!(bs.is_empty());

        for vk in [0u32, 1, 63, 64, 127, 128, 191, 192, 255] {
            assert!(!bs.contains(vk));
            assert!(!bs.set_and_get_prev(vk));
            assert!(bs.contains(vk));
            assert!(bs.set_and_get_prev(vk));
            assert!(!bs.is_empty());
        }

        // 越界 VK 必须安全忽略
        assert!(!bs.set_and_get_prev(256));
        assert!(!bs.set_and_get_prev(u32::MAX));
        assert!(!bs.contains(256));
        assert!(!bs.clear_and_get_prev(256));

        for vk in [0u32, 63, 64, 128, 192, 255] {
            assert!(bs.clear_and_get_prev(vk));
            assert!(!bs.contains(vk));
            assert!(!bs.clear_and_get_prev(vk));
        }

        assert!(!bs.is_empty());
        bs.clear_all();
        assert!(bs.is_empty());
    }
}
