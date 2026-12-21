//! 音频流式重采样、声道混音与自适应低延迟抖动缓冲（Jitter Buffer）。

use std::collections::VecDeque;

/// 将任意源采样率 + 声道数的 `f32`（`-1.0..=1.0`）交错样本转换为目标采样率 + 目标声道数（1 或 2）的 `i16` 交错样本。
pub struct StreamingResampler {
    src_rate: u32,
    dst_rate: u32,
    src_channels: usize,
    dst_channels: usize,
    phase: f64,
    prev_frame: [f32; 2],
    has_prev: bool,
}

impl StreamingResampler {
    pub fn new(src_rate: u32, src_channels: u16, dst_rate: u32, dst_channels: u8) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            dst_rate: dst_rate.max(8_000),
            src_channels: (src_channels as usize).max(1),
            dst_channels: (dst_channels as usize).clamp(1, 2),
            phase: 0.0,
            prev_frame: [0.0; 2],
            has_prev: false,
        }
    }

    pub fn push_f32(&mut self, input: &[f32], out: &mut Vec<i16>) {
        let frames = input.len() / self.src_channels;
        if frames == 0 {
            return;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);

        // 零重采样快路径（48kHz -> 48kHz 最常见）
        if self.src_rate == self.dst_rate {
            for f in 0..frames {
                let s = extract_stereo_f32(&input[f * self.src_channels..], self.src_channels);
                push_target_channels(s, self.dst_channels, out);
            }
            return;
        }

        for f in 0..frames {
            let cur = extract_stereo_f32(&input[f * self.src_channels..], self.src_channels);
            if !self.has_prev {
                self.prev_frame = cur;
                self.has_prev = true;
                self.phase = 0.0;
                continue;
            }
            while self.phase < 1.0 {
                let t = self.phase as f32;
                let l = self.prev_frame[0] + (cur[0] - self.prev_frame[0]) * t;
                let r = self.prev_frame[1] + (cur[1] - self.prev_frame[1]) * t;
                push_target_channels([l, r], self.dst_channels, out);
                self.phase += step;
            }
            self.phase -= 1.0;
            self.prev_frame = cur;
        }
    }

    pub fn push_i16(&mut self, input: &[i16], out: &mut Vec<i16>) {
        let frames = input.len() / self.src_channels;
        if frames == 0 {
            return;
        }
        if self.src_rate == self.dst_rate && self.src_channels == self.dst_channels {
            out.extend_from_slice(&input[..frames * self.src_channels]);
            return;
        }
        let mut tmp = Vec::with_capacity(input.len());
        for &s in input {
            tmp.push(f32::from(s) / 32768.0);
        }
        self.push_f32(&tmp, out);
    }
}

#[inline]
fn extract_stereo_f32(frame: &[f32], src_channels: usize) -> [f32; 2] {
    match src_channels {
        1 => {
            let v = frame[0];
            [v, v]
        }
        2 => [frame[0], frame[1]],
        // 5.1 / 7.1 环绕声柔和下混为立体声
        n if n >= 6 => {
            let c = frame[2] * 0.707;
            let l = (frame[0] + c + frame[4] * 0.5).clamp(-1.0, 1.0);
            let r = (frame[1] + c + frame[5] * 0.5).clamp(-1.0, 1.0);
            [l, r]
        }
        _ => [frame[0], frame[1]],
    }
}

#[inline]
fn push_target_channels(stereo: [f32; 2], dst_channels: usize, out: &mut Vec<i16>) {
    if dst_channels == 1 {
        let mono = ((stereo[0] + stereo[1]) * 0.5).clamp(-1.0, 1.0);
        out.push((mono * 32767.0).round() as i16);
    } else {
        out.push((stereo[0].clamp(-1.0, 1.0) * 32767.0).round() as i16);
        out.push((stereo[1].clamp(-1.0, 1.0) * 32767.0).round() as i16);
    }
}

/// 自适应低延迟抖动缓冲：
/// - 启动/欠载后预缓冲 `target_prebuffer_samples`（默认 40ms），平滑吸收 Wi-Fi/P2P 抖动；
/// - 队列积压超过 `max_buffered_samples`（默认 120ms）时丢弃最老样本，防止音画越拖越慢；
/// - 欠载时对最后 2ms 做柔和淡出至零，彻底消除断续爆音。
pub struct AudioJitterBuffer {
    channels: usize,
    prebuffer_samples: usize,
    max_samples: usize,
    queue: VecDeque<i16>,
    primed: bool,
    last_sample: [i16; 2],
}

impl AudioJitterBuffer {
    pub fn new(sample_rate: u32, channels: u8, prebuffer_ms: u32, max_ms: u32) -> Self {
        let ch = (channels as usize).clamp(1, 2);
        let pre = (sample_rate as usize * prebuffer_ms as usize / 1000) * ch;
        let max = ((sample_rate as usize * max_ms as usize / 1000) * ch).max(pre * 2);
        Self {
            channels: ch,
            prebuffer_samples: pre,
            max_samples: max,
            queue: VecDeque::with_capacity(max + pre),
            primed: false,
            last_sample: [0; 2],
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.primed = false;
        self.last_sample = [0; 2];
    }

    pub fn push(&mut self, interleaved_pcm: &[i16]) {
        if interleaved_pcm.is_empty() {
            return;
        }
        self.queue.extend(interleaved_pcm.iter().copied());
        if self.queue.len() > self.max_samples {
            // 丢弃多余的最老帧，保持声道对齐并回归目标低延迟水位
            let excess = self.queue.len() - self.prebuffer_samples;
            let drop_cnt = excess - (excess % self.channels);
            self.queue.drain(..drop_cnt);
        }
        if !self.primed && self.queue.len() >= self.prebuffer_samples {
            self.primed = true;
        }
    }

    pub fn buffered_samples(&self) -> usize {
        self.queue.len()
    }

    /// 填充 `dst`（交错 16-bit PCM）；`gain` 为线性音量倍率（`0.0..=2.0`），`muted` 时仍按节拍消费避免积压。
    pub fn pop_into_i16(&mut self, dst: &mut [i16], gain: f32, muted: bool) {
        if !self.primed {
            dst.fill(0);
            return;
        }
        let avail = self.queue.len();
        if avail < dst.len() {
            let mut i = 0usize;
            while i < avail {
                let s = self.queue.pop_front().unwrap_or(0);
                let out = if muted {
                    0
                } else {
                    (f32::from(s) * gain).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
                };
                dst[i] = out;
                self.last_sample[i % self.channels] = out;
                i += 1;
            }
            // 对欠载尾部做快速线性淡出，杜绝咔嗒爆音
            let rem = dst.len() - i;
            let fade_len = rem.min(96 * self.channels).max(1);
            for k in 0..rem {
                let fade = if k < fade_len {
                    1.0 - (k as f32 / fade_len as f32)
                } else {
                    0.0
                };
                let ch = (i + k) % self.channels;
                dst[i + k] = (f32::from(self.last_sample[ch]) * fade) as i16;
            }
            self.last_sample = [0; 2];
            self.primed = false;
            return;
        }

        for (idx, slot) in dst.iter_mut().enumerate() {
            let s = self.queue.pop_front().unwrap_or(0);
            let out = if muted {
                0
            } else {
                (f32::from(s) * gain).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
            };
            *slot = out;
            self.last_sample[idx % self.channels] = out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_converts_44100_mono_to_48000_stereo() {
        let mut rs = StreamingResampler::new(44_100, 1, 48_000, 2);
        let input = vec![0.5f32; 4410]; // 100ms mono @ 44.1kHz
        let mut out = Vec::new();
        rs.push_f32(&input, &mut out);
        // 100ms stereo @ 48kHz ≈ 9600 samples (±4 due to boundary interpolation)
        assert!((out.len() as i32 - 9600).abs() <= 8, "len={}", out.len());
        assert!(out.iter().all(|&s| (s - 16384).abs() <= 4));
    }

    #[test]
    fn jitter_buffer_primes_and_bounds_latency() {
        let mut jb = AudioJitterBuffer::new(48_000, 2, 40, 120);
        let frame = vec![1000i16; 960 * 2]; // 20ms stereo
        jb.push(&frame);
        let mut out = vec![0i16; 960 * 2];
        // Not primed yet (only 20ms < 40ms)
        jb.pop_into_i16(&mut out, 1.0, false);
        assert!(out.iter().all(|&s| s == 0));

        jb.push(&frame); // now 40ms -> primed!
        jb.pop_into_i16(&mut out, 0.5, false);
        assert!(out.iter().all(|&s| s == 500));

        // Flood 10 frames (200ms) -> bounded back down to prebuffer level (40ms)
        for _ in 0..10 {
            jb.push(&frame);
        }
        assert!(jb.buffered_samples() <= 48_000 * 2 * 120 / 1000);
    }
}
