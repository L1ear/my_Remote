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

@fragment fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let desk_dims = max(vp.desktop_size, vec2<f32>(1.0, 1.0));
    let lossless_dims = vec2<i32>(textureDimensions(desktop_lossless));
    let mask_dims = vec2<i32>(textureDimensions(tile_mask));

    var in_bounds = true;
    var desktop_px = vec2<f32>(0.0, 0.0);
    var exact_1to1 = false;

    // 统一视口映射公式：同时支持 Fit / Stretch / 1:1 / 任意自由倍率缩放 + 居中 + 超屏平移
    let local = position.xy - vp.dst_origin + vp.pan_origin;
    if local.x < 0.0 || local.y < 0.0
        || local.x >= vp.dst_size.x || local.y >= vp.dst_size.y
    {
        in_bounds = false;
    }
    let uv_fit = local / max(vp.dst_size, vec2<f32>(1.0, 1.0));
    desktop_px = uv_fit * desk_dims;
    if vp.mode == 1u
        || (abs(vp.dst_size.x - desk_dims.x) < 0.5 && abs(vp.dst_size.y - desk_dims.y) < 0.5)
    {
        exact_1to1 = true;
        desktop_px = local;
    }

    // 统一在一致控制流中执行纹理采样（满足 DX12 / Metal / Vulkan Naga 严格校验）
    // 注意：WGSL @builtin(position) 本身已处于像素中心 (x + 0.5, y + 0.5)，绝不可再叠加 +0.5，
    // 否则会造成 0.5px 偏移并对 NV12 动态层强行施加 2×2 双线性模糊！
    let uv = clamp(desktop_px / desk_dims, vec2<f32>(0.0), vec2<f32>(1.0));
    let sampled_lossless = textureSample(desktop_lossless, linear_sampler, uv);
    let y_raw = textureSample(video_y, linear_sampler, uv).r;
    let uv_raw = textureSample(video_uv, linear_sampler, uv).rg;

    if !in_bounds {
        let bg_srgb = vec3<f32>(9.0 / 255.0, 12.0 / 255.0, 18.0 / 255.0);
        let bg_out = select(bg_srgb, srgb_to_linear(bg_srgb), vp.surface_is_srgb == 1u);
        return vec4<f32>(bg_out, 1.0);
    }

    // 检查当前像素所属 64×64 瓦片是否已由 4:4:4 无损层覆盖
    let ts = max(f32(vp.tile_size), 1.0);
    let tile_coord = clamp(
        vec2<i32>(floor(desktop_px / ts)),
        vec2<i32>(0, 0),
        max(mask_dims - vec2<i32>(1, 1), vec2<i32>(0, 0)),
    );
    let mask = textureLoad(tile_mask, tile_coord, 0).r;

    if mask > 0.5 || vp.has_video == 0u {
        if exact_1to1 {
            let px = clamp(
                vec2<i32>(floor(desktop_px)),
                vec2<i32>(0, 0),
                max(lossless_dims - vec2<i32>(1, 1), vec2<i32>(0, 0)),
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
