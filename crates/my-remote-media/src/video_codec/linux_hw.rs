//! Linux 跨 GPU 硬件 H.264 编解码器（零编译期 C 头文件依赖）
//!
//! 运行时自动探测可用硬件后端（无需链接不同发行版 ABI 易碎的 `libavcodec-dev`）：
//! 1. `h264_nvenc` (NVIDIA GPU 极速低延迟)
//! 2. `h264_vaapi` (AMD / Intel Mesa VA-API `/dev/dri/renderD128`)
//! 3. `h264_qsv` (Intel QuickSync)
//! 4. `h264_v4l2m2m` (ARM / 嵌入式硬件)
//! 5. `libx264` (`-preset ultrafast -tune zerolatency` 多核回退)
//! 若系统未安装 `ffmpeg`，上层调度器会自动无缝降级到内置多核 4:4:4 无损瓦片引擎。

use super::{
    annex_b_contains_idr, bgra_to_nv12, compute_encode_dimensions,
    EncodedH264Frame, Nv12Frame, VideoDecoder, VideoEncoder, VideoEncoderConfig,
};
use anyhow::{anyhow, ensure, Context, Result};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn probe_ffmpeg_encoder(name: &str) -> bool {
    let Ok(out) = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if !text.contains(name) {
        return false;
    }
    if name == "h264_vaapi" && !Path::new("/dev/dri/renderD128").exists() {
        return false;
    }
    true
}

pub struct LinuxH264Encoder {
    cfg: VideoEncoderConfig,
    emitted: bool,
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Vec<u8>>,
    backend: String,
    enc_w: u32,
    enc_h: u32,
    nv12_scratch: Vec<u8>,
}

impl LinuxH264Encoder {
    pub fn new(cfg: VideoEncoderConfig) -> Result<Self> {
        let (enc_w, enc_h) = compute_encode_dimensions(cfg.src_width, cfg.src_height);
        let candidates = [
            "h264_nvenc",
            "h264_vaapi",
            "h264_qsv",
            "h264_v4l2m2m",
            "libx264",
        ];
        let mut chosen = None;
        for c in candidates {
            if probe_ffmpeg_encoder(c) {
                chosen = Some(c);
                break;
            }
        }
        let codec = chosen.ok_or_else(|| anyhow!("Linux 未检测到可用的 ffmpeg H.264 编码后端"))?;

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "quiet"]);
        if codec == "h264_vaapi" {
            cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
        }
        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "nv12",
            "-s:v",
            &format!("{enc_w}x{enc_h}"),
            "-r",
            &cfg.max_fps.max(1).to_string(),
            "-i",
            "pipe:0",
        ]);
        if codec == "h264_vaapi" {
            cmd.args(["-vf", "format=nv12,hwupload"]);
        }
        let gop_str = cfg.gop_frames.max(60).to_string();
        let maxrate_str = cfg.bitrate_bps.to_string();
        let bufsize_str = cfg.bitrate_bps.saturating_mul(2).to_string();
        // 将 0..=100 质量映射到 H.264 QP/CRF，并限制最差量化参数 <= 30（杜绝大范围切屏退化出 16×16 宏块方框）
        let qp = (51u32.saturating_sub((cfg.quality.clamp(10, 100) * 35) / 100)).clamp(16, 30);
        let qp_str = qp.to_string();

        cmd.args(["-c:v", codec, "-g", &gop_str, "-bf", "0"]);
        match codec {
            "h264_nvenc" => {
                // NVENC otherwise queues three more frames, which may never
                // arrive on a static desktop even with zerolatency enabled.
                cmd.args([
                    "-preset", "p1", "-tune", "ull", "-zerolatency", "1", "-delay", "0", "-rc",
                    "vbr",
                ]);
                if !cfg.use_target_bitrate {
                    cmd.args([
                        "-cq", &qp_str, "-qmax", "30", "-b:v", "0", "-maxrate", &maxrate_str,
                        "-bufsize", &bufsize_str,
                    ]);
                }
            }
            "h264_vaapi" if cfg.use_target_bitrate => {
                cmd.args(["-rc_mode", "VBR"]);
            }
            "h264_vaapi" => {
                cmd.args(["-rc_mode", "CQP", "-qp", &qp_str]);
            }
            "h264_qsv" => {
                cmd.args(["-preset", "veryfast", "-look_ahead", "0"]);
                if !cfg.use_target_bitrate {
                    cmd.args([
                        "-global_quality", &qp_str, "-qmax", "30", "-maxrate", &maxrate_str,
                        "-bufsize", &bufsize_str,
                    ]);
                }
            }
            "libx264" => {
                cmd.args(["-preset", "ultrafast", "-tune", "zerolatency"]);
                if !cfg.use_target_bitrate {
                    cmd.args([
                        "-crf", &qp_str, "-qmax", "30", "-maxrate", &maxrate_str, "-bufsize",
                        &bufsize_str,
                    ]);
                }
            }
            _ if !cfg.use_target_bitrate => {
                cmd.args(["-b:v", &maxrate_str]);
            }
            _ => {}
        }
        if cfg.use_target_bitrate {
            cmd.args([
                "-b:v", &maxrate_str, "-maxrate", &bufsize_str, "-bufsize", &bufsize_str,
            ]);
        }
        cmd.args([
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-map",
            "0:v:0",
            "-f",
            "tee",
            "[f=framecrc:flush_packets=1]pipe:2|[f=h264:flush_packets=1]pipe:1",
        ]);

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("启动 Linux ffmpeg 编码器 ({codec}) 失败"))?;

        let stdin = child.stdin.take().context("无法获取 ffmpeg stdin")?;
        let stdout = child.stdout.take().context("无法获取 ffmpeg stdout")?;
        let metadata = std::io::BufReader::new(child.stderr.take().context("ffmpeg framecrc")?);
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            if let Err(err) = super::ffmpeg_packets::read_packets(metadata, stdout, |packet| {
                tx.send(packet).is_ok()
            }) {
                tracing::warn!("ffmpeg packet framing failed: {err}");
            }
        });

        let backend = format!("Linux {codec}");
        tracing::info!("已启用 Linux H.264 编码器: {backend} ({enc_w}×{enc_h})");
        Ok(Self {
            cfg,
            emitted: false,
            child,
            stdin,
            rx,
            backend,
            enc_w,
            enc_h,
            nv12_scratch: Vec::new(),
        })
    }
}

impl Drop for LinuxH264Encoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl VideoEncoder for LinuxH264Encoder {
    fn backend_name(&self) -> String {
        self.backend.clone()
    }

    fn encode_dimensions(&self) -> (u32, u32) {
        (self.enc_w, self.enc_h)
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        _timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Option<EncodedH264Frame>> {
        // Rawvideo stdin cannot signal an IDR. Start a new stream on resync,
        // but allow a slow first frame to finish across timeout retries.
        if force_keyframe && self.emitted {
            *self = Self::new(self.cfg)?;
        }
        bgra_to_nv12(
            bgra,
            src_w,
            src_h,
            self.enc_w,
            self.enc_h,
            &mut self.nv12_scratch,
        );
        self.stdin.write_all(&self.nv12_scratch)?;
        self.stdin.flush()?;

        // Allow the initial GPU context to start without queuing a duplicate frame.
        let timeout_ms = if self.emitted { 80 } else { 750 };
        match self.rx.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok(mut annex_b) => {
                self.emitted = true;
                if let Some(rewritten) = super::sps_vui::rewrite_annex_b_sps_zero_latency(&annex_b)
                {
                    annex_b = rewritten;
                }
                let is_keyframe = annex_b_contains_idr(&annex_b);
                Ok(Some(EncodedH264Frame {
                    annex_b,
                    is_keyframe,
                    width: self.enc_w,
                    height: self.enc_h,
                }))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("Linux ffmpeg 编码进程已退出")
            }
        }
    }
}

pub struct LinuxH264Decoder {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Option<mpsc::Receiver<Nv12Frame>>,
    dims: (u32, u32),
}

impl LinuxH264Decoder {
    pub fn new() -> Result<Self> {
        let ok = Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ensure!(ok, "Linux 未检测到 ffmpeg，将自动使用内置 4:4:4 解码器");
        Ok(Self {
            child: None,
            stdin: None,
            rx: None,
            dims: (0, 0),
        })
    }

    pub fn start_for_dimensions(&mut self, width: u32, height: u32) -> Result<()> {
        if self.dims == (width, height) && self.child.is_some() {
            return Ok(());
        }
        if let Some(mut old) = self.child.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "-threads",
                "1",
                "-hwaccel",
                "auto",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "-s:v",
                &format!("{width}x{height}"),
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("启动 Linux ffmpeg 硬件解码器失败")?;

        let stdin = child.stdin.take().context("ffmpeg 解码器无 stdin")?;
        let mut stdout = child.stdout.take().context("ffmpeg 解码器无 stdout")?;
        let (tx, rx) = mpsc::channel::<Nv12Frame>();
        let y_len = (width as usize) * (height as usize);
        let uv_len = y_len / 2;

        std::thread::spawn(move || {
            let mut raw = vec![0u8; y_len + uv_len];
            while stdout.read_exact(&mut raw).is_ok() {
                let frame = Nv12Frame {
                    width,
                    height,
                    y_stride: width,
                    uv_stride: width,
                    y_plane: raw[..y_len].to_vec(),
                    uv_plane: raw[y_len..].to_vec(),
                };
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });

        self.child = Some(child);
        self.stdin = Some(stdin);
        self.rx = Some(rx);
        self.dims = (width, height);
        Ok(())
    }
}

impl Drop for LinuxH264Decoder {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl VideoDecoder for LinuxH264Decoder {
    fn backend_name(&self) -> String {
        "Linux HW/FFmpeg H.264".to_string()
    }

    fn configure_dimensions(&mut self, width: u32, height: u32) -> Result<()> {
        self.start_for_dimensions(width, height)
    }

    fn decode(&mut self, annex_b: &[u8], _timestamp_us: u64) -> Result<Option<Nv12Frame>> {
        if self.stdin.is_none() {
            return Ok(None);
        }
        if let Some(stdin) = &mut self.stdin {
            let rewritten = super::sps_vui::rewrite_annex_b_sps_zero_latency(annex_b);
            stdin.write_all(rewritten.as_deref().unwrap_or(annex_b))?;
            stdin.flush()?;
        }
        let Some(rx) = &self.rx else {
            return Ok(None);
        };
        match rx.recv_timeout(Duration::from_millis(60)) {
            Ok(mut frame) => {
                while let Ok(newer) = rx.try_recv() {
                    frame = newer;
                }
                Ok(Some(frame))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("Linux ffmpeg 解码进程已退出")
            }
        }
    }
}
