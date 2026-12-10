use crate::config::ScaleMode;
use anyhow::{Context, Result};
use my_remote_media::tile_codec::{merge_adjacent_rects_exact, DEFAULT_TILE_SIZE};
use my_remote_media::video_codec::Nv12Frame;
use my_remote_proto::DirtyRect;
use std::sync::Arc;
use winit::{dpi::PhysicalSize, window::Window};

#[repr(C)]
#[derive(Clone, Copy)]
struct ViewportUniform {
    pan_origin: [f32; 2],
    dst_origin: [f32; 2],
    dst_size: [f32; 2],
    desktop_size: [f32; 2],
    mode: u32,
    has_video: u32,
    surface_is_srgb: u32,
    tile_size: u32,
}

impl ViewportUniform {
    fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self) as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// 计算等比自适应缩放（Fit）下远端画面在当前窗口内的物理像素矩形 (x, y, w, h)
pub fn compute_fit_rect(window: (u32, u32), desktop: (u32, u32)) -> (f32, f32, f32, f32) {
    let win_w = window.0.max(1) as f32;
    let win_h = window.1.max(1) as f32;
    let desk_w = desktop.0.max(1) as f32;
    let desk_h = desktop.1.max(1) as f32;
    let scale = (win_w / desk_w).min(win_h / desk_h);
    let dst_w = (desk_w * scale).round().max(1.0);
    let dst_h = (desk_h * scale).round().max(1.0);
    let dst_x = ((win_w - dst_w) * 0.5).floor().max(0.0);
    let dst_y = ((win_h - dst_h) * 0.5).floor().max(0.0);
    (dst_x, dst_y, dst_w, dst_h)
}

/// 统一计算任意缩放模式下的画布布局：`(dst_x, dst_y, dst_w, dst_h, max_pan_x, max_pan_y)`
pub fn compute_viewport_layout(
    window: (u32, u32),
    desktop: (u32, u32),
    scale_mode: ScaleMode,
) -> (f32, f32, f32, f32, u32, u32) {
    let win_w = window.0.max(1);
    let win_h = window.1.max(1);
    let desk_w = desktop.0.max(1);
    let desk_h = desktop.1.max(1);

    match scale_mode {
        ScaleMode::Fit => {
            let (dx, dy, dw, dh) = compute_fit_rect((win_w, win_h), (desk_w, desk_h));
            (dx, dy, dw, dh, 0, 0)
        }
        ScaleMode::Stretch => (0.0, 0.0, win_w as f32, win_h as f32, 0, 0),
        ScaleMode::OneToOne => {
            let max_px = desk_w.saturating_sub(win_w);
            let max_py = desk_h.saturating_sub(win_h);
            (0.0, 0.0, desk_w as f32, desk_h as f32, max_px, max_py)
        }
        ScaleMode::CustomPercent(pct) => {
            let zoom = (pct.clamp(25, 300) as f32) / 100.0;
            let dw = ((desk_w as f32) * zoom).round().max(1.0);
            let dh = ((desk_h as f32) * zoom).round().max(1.0);
            let dx = if dw < win_w as f32 {
                ((win_w as f32 - dw) * 0.5).floor()
            } else {
                0.0
            };
            let dy = if dh < win_h as f32 {
                ((win_h as f32 - dh) * 0.5).floor()
            } else {
                0.0
            };
            let max_px = (dw as u32).saturating_sub(win_w);
            let max_py = (dh as u32).saturating_sub(win_h);
            (dx, dy, dw, dh, max_px, max_py)
        }
    }
}

/// 将平移偏移量钳制在当前缩放模式下的合法画布范围内
pub fn clamp_pan_origin(
    origin: &mut [i32; 2],
    desktop: (u32, u32),
    window: PhysicalSize<u32>,
    scale_mode: ScaleMode,
) {
    let (_, _, _, _, max_px, max_py) =
        compute_viewport_layout((window.width, window.height), desktop, scale_mode);
    origin[0] = origin[0].clamp(0, max_px as i32);
    origin[1] = origin[1].clamp(0, max_py as i32);
}

/// 判断当前缩放模式下画布是否超出窗口（需要平移交互）
pub fn can_pan_viewport(
    window: PhysicalSize<u32>,
    desktop: (u32, u32),
    scale_mode: ScaleMode,
) -> bool {
    let (_, _, _, _, max_px, max_py) =
        compute_viewport_layout((window.width, window.height), desktop, scale_mode);
    max_px > 0 || max_py > 0
}

/// 将窗口物理像素坐标精确反算为远端桌面物理像素坐标（支持 Fit / Stretch / 1:1 / 自由缩放）
pub fn map_window_px_to_remote(
    cursor_px: (f64, f64),
    window_size: PhysicalSize<u32>,
    desktop: (u32, u32),
    scale_mode: ScaleMode,
    pan_origin: [i32; 2],
) -> Option<(i32, i32)> {
    if desktop.0 == 0 || desktop.1 == 0 {
        return None;
    }
    let (cx, cy) = (cursor_px.0 as f32, cursor_px.1 as f32);
    if cx < 0.0 || cy < 0.0 {
        return None;
    }
    let (dx, dy, dw, dh, max_px, max_py) =
        compute_viewport_layout((window_size.width, window_size.height), desktop, scale_mode);
    let px = pan_origin[0].clamp(0, max_px as i32) as f32;
    let py = pan_origin[1].clamp(0, max_py as i32) as f32;
    let lx = cx - dx + px;
    let ly = cy - dy + py;
    if lx < 0.0 || ly < 0.0 || lx >= dw || ly >= dh {
        return None;
    }
    if scale_mode == ScaleMode::OneToOne
        || ((dw - desktop.0 as f32).abs() < 0.5 && (dh - desktop.1 as f32).abs() < 0.5)
    {
        let rx = lx.floor() as i32;
        let ry = ly.floor() as i32;
        if rx >= 0 && ry >= 0 && rx < desktop.0 as i32 && ry < desktop.1 as i32 {
            return Some((rx, ry));
        }
        return None;
    }
    let rx = ((lx / dw) * desktop.0 as f32)
        .floor()
        .clamp(0.0, (desktop.0 - 1) as f32) as i32;
    let ry = ((ly / dh) * desktop.1 as f32)
        .floor()
        .clamp(0.0, (desktop.1 - 1) as f32) as i32;
    Some((rx, ry))
}

#[derive(Default)]
pub(crate) struct DesktopLayer {
    generation: Option<u64>,
    texture: Option<wgpu::Texture>,
    size: (u32, u32),
    video_y_texture: Option<wgpu::Texture>,
    video_uv_texture: Option<wgpu::Texture>,
    video_size: (u32, u32),
    has_video: bool,
    has_frame_content: bool,
    tile_mask_texture: Option<wgpu::Texture>,
    tile_mask_dims: (u32, u32),
    tile_mask_cpu: Vec<u8>,
    tile_mask_dirty: bool,
    bind_group: Option<wgpu::BindGroup>,
}

/// 跨平台原生 wgpu 混合渲染器（Win DX12 / macOS Metal / Linux Vulkan）
/// 同时承载：
/// 1. 硬件 H.264 NV12 动态视频层（Y + UV 直传 GPU，BT.709 + sRGB 精确着色器解码）
/// 2. 100% 像素级无损 4:4:4 BGRA 锐化层 + 逐 64×64 瓦片蒙版无缝融合
/// 3. egui 原生 UI（主工作台与远控悬浮控制胶囊）
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    desktop: DesktopLayer,
    scale_mode: ScaleMode,
    pan_origin: [u32; 2],
    top_inset_px: u32,
    egui_renderer: egui_wgpu::Renderer,
}

impl Renderer {
    pub async fn new_shell(window: Arc<Window>) -> Result<Self> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        let surface = instance.create_surface(window)?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .context("找不到兼容的原生 GPU 适配器 (DX12 / Metal / Vulkan)")?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default(), None)
            .await?;
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("无兼容的图形交换链")?;
        // 优先选用非 sRGB 交换链（Bgra8Unorm / Rgba8Unorm），严格对齐 egui-wgpu 渲染规范：
        // egui 的顶点颜色与抗锯齿羽化均为 sRGB 预乘设计，若绑定 sRGB 交换链会被线性着色器二次压暗，
        // 导致浅色模式下圆角控件与半透明描边出现灰黑线框；同时优先 Mailbox 降低排队延迟。
        let caps = surface.get_capabilities(&adapter);
        if let Some(fmt) = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
        {
            config.format = fmt;
        }
        if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            config.present_mode = wgpu::PresentMode::Mailbox;
        }
        surface.configure(&device, &config);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Desktop linear sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Viewport uniform"),
            size: std::mem::size_of::<ViewportUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Desktop NV12 + 4:4:4 Hybrid shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("pixels.wgsl").into()),
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Desktop render pipeline"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vertex",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fragment",
                targets: &[Some(config.format.into())],
            }),
            primitive: Default::default(),
            multisample: Default::default(),
            depth_stencil: None,
            multiview: None,
        });
        let bind_group_layout = pipeline.get_bind_group_layout(0);
        let egui_renderer = egui_wgpu::Renderer::new(&device, config.format, None, 1);

        Ok(Self {
            surface,
            config,
            device,
            queue,
            sampler,
            uniform_buf,
            pipeline,
            bind_group_layout,
            desktop: DesktopLayer::default(),
            scale_mode: ScaleMode::Fit,
            pan_origin: [0, 0],
            top_inset_px: 0,
            egui_renderer,
        })
    }

    pub async fn new(window: Arc<Window>, desktop: (u32, u32)) -> Result<Self> {
        let mut this = Self::new_shell(window).await?;
        this.set_desktop_size(desktop)?;
        Ok(this)
    }

    #[allow(dead_code)]
    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn srgb_u8_to_linear(c: u8) -> f64 {
        let v = (c as f64) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn surface_clear_color(surface_is_srgb: bool, draw_desktop: bool) -> wgpu::Color {
        // 远控画布底色使用深邃黑蓝 #090C12，主界面则跟随当前深/浅色主题的 CANVAS 色，消除缩放闪烁
        let (r, g, b) = if draw_desktop || !crate::gui::is_light_theme() {
            (9u8, 12u8, 18u8)
        } else {
            (243u8, 245u8, 249u8)
        };
        if surface_is_srgb {
            wgpu::Color {
                r: Self::srgb_u8_to_linear(r),
                g: Self::srgb_u8_to_linear(g),
                b: Self::srgb_u8_to_linear(b),
                a: 1.0,
            }
        } else {
            wgpu::Color {
                r: (r as f64) / 255.0,
                g: (g as f64) / 255.0,
                b: (b as f64) / 255.0,
                a: 1.0,
            }
        }
    }

    fn create_r8_texture(&self, label: &str, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    }

    fn create_rg8_texture(&self, label: &str, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rg8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    }

    fn rebuild_bind_group(&mut self) {
        let (Some(desk), Some(vy), Some(vuv), Some(mask)) = (
            &self.desktop.texture,
            &self.desktop.video_y_texture,
            &self.desktop.video_uv_texture,
            &self.desktop.tile_mask_texture,
        ) else {
            self.desktop.bind_group = None;
            return;
        };
        let desk_view = desk.create_view(&Default::default());
        let vy_view = vy.create_view(&Default::default());
        let vuv_view = vuv.create_view(&Default::default());
        let mask_view = mask.create_view(&Default::default());

        self.desktop.bind_group = Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Desktop hybrid bind group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&desk_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&vy_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&vuv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&mask_view),
                },
            ],
        }));
    }

    pub fn set_desktop_size(&mut self, desktop: (u32, u32)) -> Result<()> {
        let (width, height) = desktop;
        if width == 0 || height == 0 {
            self.clear_desktop();
            return Ok(());
        }
        if self.desktop.size == desktop && self.desktop.texture.is_some() {
            return Ok(());
        }
        anyhow::ensure!(
            width.max(height) <= self.device.limits().max_texture_dimension_2d,
            "远程桌面超过显卡纹理尺寸限制"
        );
        let format = if self.config.format.is_srgb() {
            wgpu::TextureFormat::Bgra8UnormSrgb
        } else {
            wgpu::TextureFormat::Bgra8Unorm
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Lossless BGRA 4:4:4 desktop"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });

        let cols = width.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let rows = height.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let mask_tex = self.create_r8_texture("4:4:4 tile mask", cols, rows);

        // 分辨率切换时重置 NV12 占位纹理，彻底消除新旧分辨率切换瞬间的一帧拉伸残影
        self.desktop.video_y_texture = Some(self.create_r8_texture("NV12 Y placeholder", 2, 2));
        self.desktop.video_uv_texture = Some(self.create_rg8_texture("NV12 UV placeholder", 1, 1));
        self.desktop.video_size = (0, 0);
        self.desktop.has_video = false;
        self.desktop.has_frame_content = false;

        self.desktop.texture = Some(texture);
        self.desktop.size = desktop;
        self.desktop.tile_mask_texture = Some(mask_tex);
        self.desktop.tile_mask_dims = (cols, rows);
        self.desktop.tile_mask_cpu = vec![0u8; (cols as usize) * (rows as usize)];
        self.desktop.tile_mask_dirty = true;
        self.rebuild_bind_group();
        self.flush_tile_mask();
        self.sync_uniform();
        Ok(())
    }

    pub fn clear_desktop(&mut self) {
        self.desktop = DesktopLayer::default();
    }

    pub(crate) fn swap_desktop(&mut self, desktop: &mut DesktopLayer) {
        std::mem::swap(&mut self.desktop, desktop);
        self.sync_uniform();
    }

    pub(crate) fn sync_desktop_size(&mut self, size: (u32, u32), generation: u64) -> Result<bool> {
        if self.desktop.generation == Some(generation) {
            return Ok(false);
        }
        self.set_desktop_size(size)?;
        self.desktop.generation = Some(generation);
        Ok(true)
    }

    pub(crate) fn has_frame_content(&self) -> bool {
        self.desktop.has_frame_content
    }

    pub(crate) fn lossless_tile_mask(&self) -> &[u8] {
        &self.desktop.tile_mask_cpu
    }

    pub(crate) fn restore_frame(
        &mut self,
        nv12: Option<&Nv12Frame>,
        bgra: &[u8],
        tile_mask: &[u8],
    ) {
        if let Some(nv12) = nv12 {
            self.upload_nv12(nv12, &[]);
        }
        let (width, height) = self.desktop.size;
        if tile_mask.len() == self.desktop.tile_mask_cpu.len()
            && tile_mask.contains(&255)
            && bgra.len() == width as usize * height as usize * 4
        {
            self.upload(
                bgra,
                DirtyRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
            );
            self.desktop.tile_mask_cpu.copy_from_slice(tile_mask);
            self.desktop.tile_mask_dirty = true;
            self.flush_tile_mask();
        }
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width > 0 && size.height > 0 {
            self.config.width = size.width;
            self.config.height = size.height;
            self.surface.configure(&self.device, &self.config);
            self.sync_uniform();
        }
    }

    pub fn set_scale_mode(&mut self, mode: ScaleMode) {
        if self.scale_mode != mode {
            self.scale_mode = mode;
            self.sync_uniform();
        }
    }

    pub fn pan(&mut self, x: u32, y: u32) {
        self.pan_origin = [x, y];
        self.sync_uniform();
    }

    /// 窗口化远控时为顶部 36px 自绘状态栏留出物理像素安全区（全屏或主界面传 0）
    pub fn set_top_inset_px(&mut self, inset_px: u32) {
        if self.top_inset_px != inset_px {
            self.top_inset_px = inset_px;
            self.sync_uniform();
        }
    }

    fn sync_uniform(&self) {
        let avail_h = self.config.height.saturating_sub(self.top_inset_px).max(1);
        let desk = if self.desktop.size.0 > 0 {
            self.desktop.size
        } else {
            (self.config.width.max(1), avail_h)
        };
        let (dx, dy, dw, dh, max_px, max_py) =
            compute_viewport_layout((self.config.width, avail_h), desk, self.scale_mode);
        let px = self.pan_origin[0].min(max_px) as f32;
        let py = self.pan_origin[1].min(max_py) as f32;
        let uniform = ViewportUniform {
            pan_origin: [px, py],
            dst_origin: [dx, dy + self.top_inset_px as f32],
            dst_size: [dw, dh],
            desktop_size: [desk.0 as f32, desk.1 as f32],
            mode: if self.scale_mode == ScaleMode::OneToOne {
                1
            } else {
                0
            },
            has_video: if self.desktop.has_video { 1 } else { 0 },
            surface_is_srgb: if self.config.format.is_srgb() { 1 } else { 0 },
            tile_size: DEFAULT_TILE_SIZE,
        };
        self.queue.write_buffer(&self.uniform_buf, 0, uniform.as_bytes());
    }

    fn set_mask_rects(&mut self, rects: &[DirtyRect], val: u8) {
        let (cols, rows) = self.desktop.tile_mask_dims;
        if cols == 0 || rows == 0 || self.desktop.size.0 == 0 {
            return;
        }
        if rects.is_empty() {
            self.desktop.tile_mask_cpu.fill(val);
            self.desktop.tile_mask_dirty = true;
            return;
        }
        for rect in rects {
            let right = rect
                .x
                .saturating_add(rect.width)
                .min(self.desktop.size.0);
            let bottom = rect
                .y
                .saturating_add(rect.height)
                .min(self.desktop.size.1);
            if right <= rect.x || bottom <= rect.y {
                continue;
            }
            let r0 = rect.y / DEFAULT_TILE_SIZE;
            let r1 = bottom.div_ceil(DEFAULT_TILE_SIZE).min(rows);
            let c0 = rect.x / DEFAULT_TILE_SIZE;
            let c1 = right.div_ceil(DEFAULT_TILE_SIZE).min(cols);
            for row in r0..r1 {
                let base = (row * cols) as usize;
                self.desktop.tile_mask_cpu[base + c0 as usize..base + c1 as usize].fill(val);
            }
        }
        self.desktop.tile_mask_dirty = true;
    }

    pub fn flush_tile_mask(&mut self) {
        if !self.desktop.tile_mask_dirty {
            return;
        }
        let Some(tex) = &self.desktop.tile_mask_texture else {
            return;
        };
        let (cols, rows) = self.desktop.tile_mask_dims;
        if cols == 0 || rows == 0 || self.desktop.tile_mask_cpu.len() != (cols * rows) as usize {
            return;
        }
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &self.desktop.tile_mask_cpu,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(cols),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: cols,
                height: rows,
                depth_or_array_layers: 1,
            },
        );
        self.desktop.tile_mask_dirty = false;
    }

    /// 上传 4:4:4 无损脏矩形到 GPU，并将对应瓦片蒙版置为 255（100% 锐利层生效）
    pub fn upload(&mut self, frame: &[u8], rect: DirtyRect) {
        let Some(texture) = &self.desktop.texture else {
            return;
        };
        let pitch = texture.width() * 4;
        let offset = (rect.y * pitch + rect.x * 4) as usize;
        if offset >= frame.len() || rect.width == 0 || rect.height == 0 {
            return;
        }
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: rect.x,
                    y: rect.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &frame[offset..],
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: rect.width,
                height: rect.height,
                depth_or_array_layers: 1,
            },
        );
        self.set_mask_rects(&[rect], 255);
        self.desktop.has_frame_content = true;
    }

    /// 批量上传多个独立 4:4:4 脏瓦片（先做无损相邻合并减少 GPU write_texture 次数，同时绝不合并非相邻区避免误传！）
    pub fn upload_lossless_rects(&mut self, frame: &[u8], rects: &[DirtyRect]) {
        if rects.is_empty() {
            return;
        }
        let merged = merge_adjacent_rects_exact(rects);
        for &r in &merged {
            self.upload(frame, r);
        }
        self.flush_tile_mask();
    }

    /// 上传硬件 H.264 解码产出的 NV12 帧（仅 1.5 字节/像素，且仅清除本帧涉及的脏区蒙版，保留静止区 4:4:4 清晰度）
    pub fn upload_nv12(&mut self, nv12: &Nv12Frame, dirty_rects: &[DirtyRect]) {
        let vw = nv12.width;
        let vh = nv12.height;
        if vw < 2 || vh < 2 {
            return;
        }
        if self.desktop.video_size != (vw, vh) || self.desktop.video_y_texture.is_none() {
            self.desktop.video_y_texture = Some(self.create_r8_texture("NV12 Y plane", vw, vh));
            self.desktop.video_uv_texture =
                Some(self.create_rg8_texture("NV12 UV plane", vw / 2, vh / 2));
            self.desktop.video_size = (vw, vh);
            self.rebuild_bind_group();
        }
        if let (Some(vy), Some(vuv)) = (
            &self.desktop.video_y_texture,
            &self.desktop.video_uv_texture,
        ) {
            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: vy,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &nv12.y_plane,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(nv12.y_stride),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: vw,
                    height: vh,
                    depth_or_array_layers: 1,
                },
            );
            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: vuv,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &nv12.uv_plane,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(nv12.uv_stride),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: vw / 2,
                    height: vh / 2,
                    depth_or_array_layers: 1,
                },
            );
        }
        if !self.desktop.has_video {
            self.desktop.has_video = true;
            self.sync_uniform();
        }
        self.desktop.has_frame_content = true;
        // 仅在运动涉及的脏区切回 60fps NV12 层；若无脏区提示（全屏滚动/视频），则整屏显示 NV12 层
        self.set_mask_rects(dirty_rects, 0);
        self.flush_tile_mask();
    }

    /// 渲染帧：可选先画远控桌面（NV12 + 4:4:4 混合层），再叠加 egui 原生 UI
    pub fn render_with_egui(
        &mut self,
        draw_desktop: bool,
        egui_ctx: &egui::Context,
        full_output: egui::FullOutput,
        pixels_per_point: f32,
    ) -> Result<bool> {
        self.flush_tile_mask();
        let target = match self.surface.get_current_texture() {
            Ok(texture) => texture,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(e) => return Err(e.into()),
        };

        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };
        let paint_jobs = egui_ctx.tessellate(full_output.shapes, pixels_per_point);

        for (id, delta) in &full_output.textures_delta.set {
            self.egui_renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }

        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen_desc,
        );

        let view = target.texture.create_view(&Default::default());
        let clear = Self::surface_clear_color(self.config.format.is_srgb(), draw_desktop);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Main UI + Desktop Hybrid Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            if draw_desktop && self.desktop.has_frame_content {
                if let Some(group) = &self.desktop.bind_group {
                    let inset = self.top_inset_px.min(self.config.height.saturating_sub(1));
                    if inset > 0 {
                        pass.set_scissor_rect(
                            0,
                            inset,
                            self.config.width.max(1),
                            self.config.height.saturating_sub(inset).max(1),
                        );
                    }
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, group, &[]);
                    pass.draw(0..3, 0..1);
                    if inset > 0 {
                        pass.set_scissor_rect(0, 0, self.config.width.max(1), self.config.height.max(1));
                    }
                }
            }
            self.egui_renderer
                .render(&mut pass, &paint_jobs, &screen_desc);
        }

        self.queue.submit([encoder.finish()]);
        target.present();

        for id in &full_output.textures_delta.free {
            self.egui_renderer.free_texture(id);
        }
        Ok(true)
    }

    pub fn draw(&mut self) -> Result<bool> {
        self.flush_tile_mask();
        let target = match self.surface.get_current_texture() {
            Ok(texture) => texture,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let view = target.texture.create_view(&Default::default());
        let clear = Self::surface_clear_color(self.config.format.is_srgb(), true);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            if self.desktop.has_frame_content {
                if let Some(group) = &self.desktop.bind_group {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, group, &[]);
                    pass.draw(0..3, 0..1);
                }
            }
        }
        self.queue.submit([encoder.finish()]);
        target.present();
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hybrid_pixels_wgsl_passes_wgpu_naga_uniformity_validation() {
        let instance = wgpu::Instance::default();
        let Some(adapter) =
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                }))
        else {
            return;
        };
        let Ok((device, _queue)) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None))
        else {
            return;
        };
        let _shader = device.create_shader_module(wgpu::include_wgsl!("pixels.wgsl"));
    }

    #[test]
    fn sharp_bilinear_formula_is_exact_at_integer_hidpi_scales_and_smooth_on_downscale() {
        fn sharp_bilinear_1d(px: f32, scale: f32) -> f32 {
            let eff = scale.max(1.0);
            let rel = px - 0.5;
            let base = rel.floor();
            let f = rel - base;
            let sharp_f = ((f - 0.5) * eff + 0.5).clamp(0.0, 1.0);
            base + sharp_f + 0.5
        }

        // 2x HiDPI (2560x1440 -> 5120x2880): 每个源像素的 2 个子像素必须精确命中源像素中心 k + 0.5，零串色！
        for k in 0..16 {
            let left_sub = ((2 * k) as f32 + 0.5) / 2.0;
            let right_sub = ((2 * k + 1) as f32 + 0.5) / 2.0;
            assert!((sharp_bilinear_1d(left_sub, 2.0) - (k as f32 + 0.5)).abs() < 1e-6);
            assert!((sharp_bilinear_1d(right_sub, 2.0) - (k as f32 + 0.5)).abs() < 1e-6);
        }

        // 3x HiDPI: 3 个子像素全部精确命中源像素中心 k + 0.5
        for k in 0..8 {
            for sub in 0..3 {
                let p = ((3 * k + sub) as f32 + 0.5) / 3.0;
                assert!((sharp_bilinear_1d(p, 3.0) - (k as f32 + 0.5)).abs() < 1e-5);
            }
        }

        // 缩小 (0.5x): 退回恒等映射（标准双线性，不产生下采样锯齿）
        for &p in &[0.25f32, 0.75, 1.33, 5.8] {
            assert!((sharp_bilinear_1d(p, 0.5) - p).abs() < 1e-6);
        }

        // 窗口化非整数放大 (1.95x): 像素内部中心保持无串色，边界保留平滑过渡
        let interior = sharp_bilinear_1d(5.6, 1.95);
        assert!((interior - 5.5).abs() < 1e-6);
        let boundary = sharp_bilinear_1d(6.0, 1.95);
        assert!((boundary - 6.0).abs() < 1e-6);
    }
}
