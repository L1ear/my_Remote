struct ViewportUniform {
    // 1:1 模式平移偏移（物理像素）
    pan_origin: vec2<f32>,
    // Fit 模式下画面在窗口中的绘制起点（物理像素）
    dst_origin: vec2<f32>,
    // Fit 模式下画面在窗口中的绘制宽高（物理像素）
    dst_size: vec2<f32>,
    // 远端逻辑桌面物理尺寸（像素）
    desktop_size: vec2<f32>,
    // 0 = Fit 等比自适应缩放, 1 = 1:1 原始物理像素点对点
    mode: u32,
    // 1 = 硬件 H.264 NV12 视频层已就绪
    has_video: u32,
    // 1 = 渲染目标为 sRGB 交换链（需对 BT.709 解码出的 sRGB 执行精确 EOTF，确保与 4:4:4 无损层亮度零跳变）
    surface_is_srgb: u32,
    // 4:4:4 瓦片蒙版单元尺寸（默认 64）
    tile_size: u32,
};

@group(0) @binding(0) var desktop_lossless: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<uniform> vp: ViewportUniform;
@group(0) @binding(3) var video_y: texture_2d<f32>;
@group(0) @binding(4) var video_uv: texture_2d<f32>;
@group(0) @binding(5) var tile_mask: texture_2d<f32>;

@vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_channel_to_linear(rgb.r),
        srgb_channel_to_linear(rgb.g),
        srgb_channel_to_linear(rgb.b),
    );
}

/// HiDPI 锐利像素缩放（Sharp-Bilinear / Texel-Edge AA）：
/// - 放大（scale > 1.0）时仅在相邻源像素交界的 1 个目标像素宽内做抗锯齿，像素内部 100% 保持锐利无串色；
///   * 在 2× / 3× 等整数倍放大（如物理 2K 屏开 macOS 5K HiDPI 跑 2K 远端）数学等价于精确像素复制，彻底根除双线性二次发糊；
///   * 在 1.33× / 1.85× / 1.95× 等窗口化小数倍放大时文字边缘依然锐利清晰；
/// - 缩小（scale <= 1.0）时 `eff_scale = 1.0`，自动退回标准双线性采样避免下采样锯齿。
fn sharp_bilinear_px(px: vec2<f32>, scale: vec2<f32>) -> vec2<f32> {
    let eff_scale = max(scale, vec2<f32>(1.0, 1.0));
    let rel = px - vec2<f32>(0.5, 0.5);
    let base = floor(rel);
    let f = rel - base;
    let sharp_f = clamp(
        (f - vec2<f32>(0.5, 0.5)) * eff_scale + vec2<f32>(0.5, 0.5),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    return base + sharp_f + vec2<f32>(0.5, 0.5);
}

@fragment fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let desk_dims = max(vp.desktop_size, vec2<f32>(1.0, 1.0));
    let lossless_dims = vec2<i32>(textureDimensions(desktop_lossless));
    let mask_dims = vec2<i32>(textureDimensions(tile_mask));
    let y_dims = max(vec2<f32>(textureDimensions(video_y)), vec2<f32>(1.0, 1.0));

    var in_bounds = true;
    var desktop_px = vec2<f32>(0.0, 0.0);

    // 统一视口映射公式：同时支持 Fit / Stretch / 1:1 / 任意自由倍率缩放 + 居中 + 超屏平移
    let local = position.xy - vp.dst_origin + vp.pan_origin;
    if local.x < 0.0 || local.y < 0.0
        || local.x >= vp.dst_size.x || local.y >= vp.dst_size.y
    {
        in_bounds = false;
    }
    let safe_dst = max(vp.dst_size, vec2<f32>(1.0, 1.0));
    let scale = safe_dst / desk_dims;
    let nearest_int_scale = max(round(scale), vec2<f32>(1.0, 1.0));
    // 1:1 或严格整数倍放大（如 2K 画面全屏渲染到 macOS 5K HiDPI 2× 画布）：
    // 直接走无损像素直采 textureLoad，规避采样器双线性插值与系统缩回物理屏叠加导致的二次糊化。
    let exact_int_scale = vp.mode == 1u
        || (abs(vp.dst_size.x - desk_dims.x * nearest_int_scale.x) < 0.5
            && abs(vp.dst_size.y - desk_dims.y * nearest_int_scale.y) < 0.5);

    let uv_fit = local / safe_dst;
    desktop_px = uv_fit * desk_dims;
    if vp.mode == 1u {
        desktop_px = local;
    }

    // 检查当前像素所属 32×32 瓦片是否已由 4:4:4 无损层覆盖，并做邻接蒙版感知的边界钳制：
    // 在 Fit / Stretch / 自由倍率缩放下，若当前瓦片为 mask=1（新画面无损层）而相邻 32×32 瓦片为 mask=0（走 NV12 动态层，
    // 其 desktop_lossless 纹理内仍残留上一屏旧像素或未初始化黑底），直接对 desktop_lossless 做双线性采样会把旧像素混入瓦片四边，
    // 从而在画面上描出肉眼可见的 32×32 小方框！对未就绪邻接方向将采样坐标钳制在本瓦片纹素中心包络内即可 100% 根除渗色。
    let ts_i = i32(max(vp.tile_size, 1u));
    let ts = f32(ts_i);
    let max_mask = max(mask_dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let max_lossless = max(lossless_dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let tile_coord = clamp(
        vec2<i32>(floor(desktop_px / ts)),
        vec2<i32>(0, 0),
        max_mask,
    );
    let mask = textureLoad(tile_mask, tile_coord, 0).r;

    let tile_min_px = tile_coord * ts_i;
    let tile_max_px = min(tile_min_px + vec2<i32>(ts_i, ts_i), lossless_dims) - vec2<i32>(1, 1);
    let min_center = vec2<f32>(tile_min_px) + vec2<f32>(0.5, 0.5);
    let max_center = max(vec2<f32>(tile_max_px) + vec2<f32>(0.5, 0.5), min_center);

    let dx = select(0, -1, desktop_px.x < min_center.x)
        + select(0, 1, desktop_px.x > max_center.x);
    let dy = select(0, -1, desktop_px.y < min_center.y)
        + select(0, 1, desktop_px.y > max_center.y);
    let nx_mask = textureLoad(
        tile_mask,
        clamp(tile_coord + vec2<i32>(dx, 0), vec2<i32>(0, 0), max_mask),
        0,
    ).r;
    let ny_mask = textureLoad(
        tile_mask,
        clamp(tile_coord + vec2<i32>(0, dy), vec2<i32>(0, 0), max_mask),
        0,
    ).r;
    let nxy_mask = textureLoad(
        tile_mask,
        clamp(tile_coord + vec2<i32>(dx, dy), vec2<i32>(0, 0), max_mask),
        0,
    ).r;

    let clamp_x = (dx != 0 && nx_mask <= 0.5)
        || (dx != 0 && dy != 0 && nxy_mask <= 0.5);
    let clamp_y = (dy != 0 && ny_mask <= 0.5)
        || (dx != 0 && dy != 0 && nxy_mask <= 0.5);
    let clamped_px = vec2<f32>(
        select(desktop_px.x, clamp(desktop_px.x, min_center.x, max_center.x), clamp_x),
        select(desktop_px.y, clamp(desktop_px.y, min_center.y, max_center.y), clamp_y),
    );
    let lossless_px = select(desktop_px, clamped_px, vp.has_video != 0u);

    // 统一在一致控制流中执行纹理采样（满足 DX12 / Metal / Vulkan Naga 严格校验）
    // 注意：WGSL @builtin(position) 本身已处于像素中心 (x + 0.5, y + 0.5)，绝不可再叠加 +0.5，
    // 否则会造成 0.5px 偏移并对 NV12 动态层强行施加 2×2 双线性模糊！
    let uv = clamp(desktop_px / desk_dims, vec2<f32>(0.0), vec2<f32>(1.0));
    let sharp_lossless_px = sharp_bilinear_px(lossless_px, scale);
    let lossless_uv = clamp(sharp_lossless_px / desk_dims, vec2<f32>(0.0), vec2<f32>(1.0));
    let y_scale = safe_dst / y_dims;
    let sharp_y_uv = clamp(sharp_bilinear_px(uv * y_dims, y_scale) / y_dims, vec2<f32>(0.0), vec2<f32>(1.0));
    let sampled_lossless = textureSample(desktop_lossless, linear_sampler, lossless_uv);
    let y_raw = textureSample(video_y, linear_sampler, sharp_y_uv).r;
    let uv_raw = textureSample(video_uv, linear_sampler, uv).rg;

    if !in_bounds {
        let bg_srgb = vec3<f32>(9.0 / 255.0, 12.0 / 255.0, 18.0 / 255.0);
        let bg_out = select(bg_srgb, srgb_to_linear(bg_srgb), vp.surface_is_srgb == 1u);
        return vec4<f32>(bg_out, 1.0);
    }

    if mask > 0.5 || vp.has_video == 0u {
        if exact_int_scale {
            let px = clamp(
                vec2<i32>(floor(desktop_px)),
                vec2<i32>(0, 0),
                max_lossless,
            );
            return textureLoad(desktop_lossless, px, 0);
        }
        return sampled_lossless;
    }

    // 硬件 H.264 NV12 层：GPU 原生 BT.709 Limited Range (16..235 / 16..240) → RGB
    let y_val = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
    let u_val = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
    let v_val = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    let rgb_srgb = clamp(
        vec3<f32>(
            y_val + 1.5748 * v_val,
            y_val - 0.187324 * u_val - 0.468124 * v_val,
            y_val + 1.8556 * u_val,
        ),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    let rgb_out = select(rgb_srgb, srgb_to_linear(rgb_srgb), vp.surface_is_srgb == 1u);
    return vec4<f32>(rgb_out, 1.0);
}
