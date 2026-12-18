//! [Hydrogen-5] Multi-pass D3D11 + HLSL render pipeline (Separable Gaussian frosted blur, SDF cards, glass HUD).
#![allow(dead_code)]

use crate::capture::window_capture::is_rect_completely_covered;
use crate::gpu::GpuContext;
use crate::render::text::TextRenderer;
use crate::types::{
    GlassPanelPose, GpuTexture, OverlayMode, RectF, RectPx, RenderScene, TextureProvider,
    WindowCardPose,
};
use std::ffi::{c_void, CString};
use std::mem::size_of;
use windows::core::{Interface, Result, PCSTR};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC, D3D11_CLEAR_DEPTH, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_ALWAYS, D3D11_COMPARISON_LESS, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
    D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_WRITE_MASK_ALL, D3D11_DEPTH_WRITE_MASK_ZERO,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D16_UNORM, DXGI_SAMPLE_DESC,
};

const BLUR_KAWASE_HLSL: &str = include_str!("../../shaders/blur_kawase.hlsl");
const CARD_SDF_HLSL: &str = include_str!("../../shaders/card_sdf.hlsl");
const HUD_GLASS_HLSL: &str = include_str!("../../shaders/hud_glass.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
struct BlurParams {
    texel_size: [f32; 2],
    offset: f32,
    backdrop_dim: f32,
    backdrop_alpha: f32,
    texel_size_b: [f32; 2],
    glass_t: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CardParams {
    rect_px: [f32; 4],
    screen_size: [f32; 2],
    corner_radius: f32,
    alpha: f32,
    shadow_strength: f32,
    elevation: f32,
    highlight: f32,
    dim: f32,
    has_texture: f32,
    use_tex_alpha: f32,
    shadow_scale: f32,
    dpi_scale: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GlassParams {
    rect_px: [f32; 4],
    screen_size: [f32; 2],
    corner_radius: f32,
    alpha: f32,
    tint_rgba: [f32; 4],
    border_rgba: [f32; 4],
    shadow_strength: f32,
    blur_strength: f32,
    has_backdrop: f32,
    _pad0: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadParams {
    rect_px: [f32; 4],
    screen_size: [f32; 2],
    corner_radius: f32,
    alpha: f32,
    color_mul: [f32; 4],
    is_premultiplied: f32,
    has_texture: f32,
    stroke_width: f32,
    dash_period: f32,
}

struct RenderTarget2D {
    _texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}

impl RenderTarget2D {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();

            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
            let rtv = rtv.unwrap();

            let mut srv: Option<ID3D11ShaderResourceView> = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            let srv = srv.unwrap();

            Ok(Self {
                _texture: texture,
                rtv,
                srv,
                width: w,
                height: h,
            })
        }
    }
}

struct DepthTarget2D {
    _texture: ID3D11Texture2D,
    dsv: ID3D11DepthStencilView,
    width: u32,
    height: u32,
}

impl DepthTarget2D {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_D16_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();
            let mut dsv: Option<ID3D11DepthStencilView> = None;
            device.CreateDepthStencilView(&texture, None, Some(&mut dsv))?;
            Ok(Self {
                _texture: texture,
                dsv: dsv.unwrap(),
                width: w,
                height: h,
            })
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BlurCacheKey {
    source_ptr: usize,
    source_gen: u64,
    source_w: u32,
    source_h: u32,
    target_w: u32,
    target_h: u32,
}

struct BlurTargets {
    base_width: u32,
    base_height: u32,
    half_a: RenderTarget2D,
    half_b: RenderTarget2D,
    quarter: RenderTarget2D,
    quarter_b: RenderTarget2D,
    eighth: RenderTarget2D,
    eighth_b: RenderTarget2D,
    cached_key: Option<BlurCacheKey>,
    half_downsampled: bool,
    half_blurred: bool,
    quarter_blurred: bool,
    eighth_blurred: bool,
}

impl BlurTargets {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        Ok(Self {
            base_width: w,
            base_height: h,
            half_a: RenderTarget2D::new(device, (w / 2).max(1), (h / 2).max(1))?,
            half_b: RenderTarget2D::new(device, (w / 2).max(1), (h / 2).max(1))?,
            quarter: RenderTarget2D::new(device, (w / 4).max(1), (h / 4).max(1))?,
            quarter_b: RenderTarget2D::new(device, (w / 4).max(1), (h / 4).max(1))?,
            eighth: RenderTarget2D::new(device, (w / 8).max(1), (h / 8).max(1))?,
            eighth_b: RenderTarget2D::new(device, (w / 8).max(1), (h / 8).max(1))?,
            cached_key: None,
            half_downsampled: false,
            half_blurred: false,
            quarter_blurred: false,
            eighth_blurred: false,
        })
    }
}

/// Resolution scale (`num / den`) for Mission Control motion frames.
/// `1 / 1` keeps every animation frame at razor-sharp native monitor resolution;
/// `3 / 4` (0.75x) reduces pixel count to 56% with minimal visual softening.
pub(crate) const MOTION_SCALE_NUM: u32 = 3;
pub(crate) const MOTION_SCALE_DEN: u32 = 4;

#[inline]
pub(crate) fn motion_surface_size(native_w: u32, native_h: u32) -> (u32, u32) {
    let w = ((native_w.max(1) as u64 * MOTION_SCALE_NUM as u64) / MOTION_SCALE_DEN as u64).max(1)
        as u32;
    let h = ((native_h.max(1) as u64 * MOTION_SCALE_NUM as u64) / MOTION_SCALE_DEN as u64).max(1)
        as u32;
    (w, h)
}

/// Returns `true` when Mission Control is actively animating past Frame 0's sharp handoff and
/// scaled motion rendering (`MOTION_SCALE_NUM < MOTION_SCALE_DEN`) is enabled.
#[inline]
pub(crate) fn should_use_half_res_transient(
    scene: &RenderScene,
    target_w: u32,
    target_h: u32,
) -> bool {
    should_use_half_res_transient_ex(scene, target_w, target_h, false)
}

#[inline]
pub(crate) fn should_use_half_res_transient_ex(
    scene: &RenderScene,
    target_w: u32,
    target_h: u32,
    is_exiting: bool,
) -> bool {
    MOTION_SCALE_NUM < MOTION_SCALE_DEN
        && scene.is_animating
        && scene.allow_half_res_motion
        && scene.mode == OverlayMode::MissionControl
        && scene.overlay_opacity >= 0.999
        && scene.backdrop_alpha >= 0.999
        && (scene.blur_strength > 0.005 || is_exiting)
        && target_w >= 1280
        && target_h >= 720
}

#[inline]
fn card_early_z_inset(corner_radius: f32) -> f32 {
    if corner_radius <= 0.5 {
        4.0
    } else {
        (corner_radius * 0.35 + 4.0).ceil()
    }
}

/// Quantize dynamic card label max widths into 16px buckets so spring width animations do not
/// trigger synchronous DirectWrite re-rasterization on every frame.
#[inline]
pub(crate) fn quantize_text_width(raw_px: f32) -> f32 {
    ((raw_px / 16.0).floor() * 16.0).max(24.0)
}

#[inline]
fn card_quad_margin(card: &WindowCardPose, dpi_scale: f32) -> f32 {
    let elev = card.elevation.max(0.0);
    let hl = card.highlight.max(0.0);
    let sc = if card.shadow_scale > 0.01 {
        card.shadow_scale.clamp(0.25, 1.0)
    } else {
        1.0
    };
    let dpi = if dpi_scale > 0.25 { dpi_scale } else { 1.0 };
    let px_scale = sc * dpi;
    if card.shadow_strength <= 0.001 && hl <= 0.005 {
        2.0
    } else if card.shadow_strength <= 0.001 {
        16.0 * dpi + hl * 14.0
    } else {
        ((64.0 + elev * 14.0) * px_scale).max(32.0) + hl * 14.0
    }
}

#[inline]
fn card_opaque_inner_rect(
    card: &WindowCardPose,
    has_alpha_mask: bool,
    viewport_w: i32,
    viewport_h: i32,
) -> Option<RectPx> {
    if card.alpha < 0.999 || has_alpha_mask || card.rect.w <= 2.0 || card.rect.h <= 2.0 {
        return None;
    }
    let rect = if card.corner_radius <= 0.5 {
        let left = if card.rect.x <= 0.0 {
            0
        } else {
            (card.rect.x + 1.0).ceil() as i32
        };
        let top = if card.rect.y <= 0.0 {
            0
        } else {
            (card.rect.y + 1.0).ceil() as i32
        };
        let right = if card.rect.right() >= viewport_w as f32 {
            viewport_w
        } else {
            (card.rect.right() - 1.0).floor() as i32
        };
        let bottom = if card.rect.bottom() >= viewport_h as f32 {
            viewport_h
        } else {
            (card.rect.bottom() - 1.0).floor() as i32
        };
        RectPx::new(left, top, right, bottom)
    } else {
        // Inscribed rectangle strictly inside rounded corners (1 - 1/sqrt(2) ~= 0.293; 0.35 + 1.5px
        // guarantees card_mask == 1.0 everywhere inside).
        let inset = (card.corner_radius * 0.35 + 1.5).ceil();
        RectPx::new(
            (card.rect.x + inset).ceil() as i32,
            (card.rect.y + inset).ceil() as i32,
            (card.rect.right() - inset).floor() as i32,
            (card.rect.bottom() - inset).floor() as i32,
        )
    };
    rect.clamp_to(RectPx::new(0, 0, viewport_w, viewport_h))
}

/// Filter `sorted_back_to_front` card indices by skipping any card whose entire viewport-clamped
/// expanded bounds (including shadow and selection halo) are 100% covered by higher-Z opaque cards.
pub(crate) fn cull_occluded_cards<F>(
    cards: &[WindowCardPose],
    sorted_back_to_front: &[usize],
    dpi_scale: f32,
    viewport_w: u32,
    viewport_h: u32,
    mut card_has_alpha_mask: F,
    occluders: &mut Vec<RectPx>,
    visible_out: &mut Vec<usize>,
) where
    F: FnMut(&WindowCardPose) -> bool,
{
    occluders.clear();
    visible_out.clear();
    let vp_w = viewport_w.max(1) as i32;
    let vp_h = viewport_h.max(1) as i32;
    let viewport = RectPx::new(0, 0, vp_w, vp_h);

    for &idx in sorted_back_to_front.iter().rev() {
        let card = &cards[idx];
        if card.alpha <= 0.001 || card.rect.w <= 0.5 || card.rect.h <= 0.5 {
            continue;
        }
        let margin = card_quad_margin(card, dpi_scale);
        let expanded = RectPx::new(
            (card.rect.x - margin).floor() as i32,
            (card.rect.y - margin).floor() as i32,
            (card.rect.right() + margin).ceil() as i32,
            (card.rect.bottom() + margin).ceil() as i32,
        );
        let Some(clamped) = expanded.clamp_to(viewport) else {
            continue;
        };
        if !occluders.is_empty() && is_rect_completely_covered(clamped, occluders) {
            continue;
        }
        visible_out.push(idx);
        if let Some(occ) = card_opaque_inner_rect(card, card_has_alpha_mask(card), vp_w, vp_h) {
            occluders.push(occ);
        }
    }

    visible_out.reverse();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlurLevel {
    Sharp,
    Half,
    Quarter,
    Eighth,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ProgressiveBlurPlan {
    pub sigma_full: f32,
    pub glass_t: f32,
    pub run_half: Option<f32>,
    pub run_quarter: Option<f32>,
    pub run_eighth: Option<f32>,
    pub level_a: BlurLevel,
    pub level_b: BlurLevel,
    pub blend: f32,
}

#[inline]
fn smoothstep01(x: f32) -> f32 {
    let t = x.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub(crate) fn compute_progressive_blur_plan(
    blur_strength: f32,
    force_deep: bool,
) -> ProgressiveBlurPlan {
    if force_deep {
        let t = blur_strength.max(0.85).clamp(0.0, 1.0);
        let sigma_full = 42.0 * t.powf(1.55);
        return ProgressiveBlurPlan {
            sigma_full,
            glass_t: t,
            run_half: None,
            run_quarter: None,
            run_eighth: Some((sigma_full / 8.0).max(2.0)),
            level_a: BlurLevel::Eighth,
            level_b: BlurLevel::Eighth,
            blend: 0.0,
        };
    }

    let t = blur_strength.clamp(0.0, 1.0);
    let glass_t = t;
    let sigma_full = 42.0 * t.powf(1.55);

    if sigma_full <= 0.05 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: None,
            run_quarter: None,
            run_eighth: None,
            level_a: BlurLevel::Sharp,
            level_b: BlurLevel::Sharp,
            blend: 0.0,
        }
    } else if sigma_full <= 1.4 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: Some((sigma_full * 0.5).max(0.35)),
            run_quarter: None,
            run_eighth: None,
            level_a: BlurLevel::Sharp,
            level_b: BlurLevel::Half,
            blend: smoothstep01((sigma_full - 0.05) / (1.4 - 0.05)),
        }
    } else if sigma_full <= 4.5 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: Some(sigma_full * 0.5),
            run_quarter: None,
            run_eighth: None,
            level_a: BlurLevel::Half,
            level_b: BlurLevel::Half,
            blend: 0.0,
        }
    } else if sigma_full <= 7.5 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: Some(sigma_full * 0.5),
            run_quarter: Some(sigma_full * 0.25),
            run_eighth: None,
            level_a: BlurLevel::Half,
            level_b: BlurLevel::Quarter,
            blend: smoothstep01((sigma_full - 4.5) / (7.5 - 4.5)),
        }
    } else if sigma_full <= 13.0 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: None,
            run_quarter: Some(sigma_full * 0.25),
            run_eighth: None,
            level_a: BlurLevel::Quarter,
            level_b: BlurLevel::Quarter,
            blend: 0.0,
        }
    } else if sigma_full <= 19.0 {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: None,
            run_quarter: Some(sigma_full * 0.25),
            run_eighth: Some(sigma_full * 0.125),
            level_a: BlurLevel::Quarter,
            level_b: BlurLevel::Eighth,
            blend: smoothstep01((sigma_full - 13.0) / (19.0 - 13.0)),
        }
    } else {
        ProgressiveBlurPlan {
            sigma_full,
            glass_t,
            run_half: None,
            run_quarter: None,
            run_eighth: Some(sigma_full * 0.125),
            level_a: BlurLevel::Eighth,
            level_b: BlurLevel::Eighth,
            blend: 0.0,
        }
    }
}

fn resolve_blur_level(
    level: BlurLevel,
    sharp_srv: &ID3D11ShaderResourceView,
    bt: &BlurTargets,
) -> (ID3D11ShaderResourceView, [f32; 2]) {
    match level {
        BlurLevel::Sharp => (sharp_srv.clone(), [0.0, 0.0]),
        BlurLevel::Half => (
            bt.half_a.srv.clone(),
            [1.0 / bt.half_a.width as f32, 1.0 / bt.half_a.height as f32],
        ),
        BlurLevel::Quarter => (
            bt.quarter.srv.clone(),
            [1.0 / bt.quarter.width as f32, 1.0 / bt.quarter.height as f32],
        ),
        BlurLevel::Eighth => (
            bt.eighth.srv.clone(),
            [1.0 / bt.eighth.width as f32, 1.0 / bt.eighth.height as f32],
        ),
    }
}

pub struct RenderPipeline {
    vs_fullscreen: ID3D11VertexShader,
    ps_downsample: ID3D11PixelShader,
    ps_gaussian_h: ID3D11PixelShader,
    ps_gaussian_v: ID3D11PixelShader,
    ps_backdrop: ID3D11PixelShader,
    ps_blit: ID3D11PixelShader,

    vs_card: ID3D11VertexShader,
    ps_card: ID3D11PixelShader,
    vs_card_interior: ID3D11VertexShader,
    ps_card_interior: ID3D11PixelShader,

    vs_glass_panel: ID3D11VertexShader,
    ps_glass_panel: ID3D11PixelShader,
    vs_textured_quad: ID3D11VertexShader,
    ps_textured_quad: ID3D11PixelShader,

    blend_premul: ID3D11BlendState,
    blend_opaque: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    depth_stencil: ID3D11DepthStencilState,
    depth_write_less: ID3D11DepthStencilState,
    depth_test_less: ID3D11DepthStencilState,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,

    blur_targets: Option<BlurTargets>,
    transient_rt: Option<RenderTarget2D>,
    depth_target: Option<DepthTarget2D>,
    text: TextRenderer,
    card_order: Vec<usize>,
    visible_card_order: Vec<usize>,
    card_occluders: Vec<RectPx>,
    backbuffer_rtvs: Vec<(usize, u32, u32, ID3D11RenderTargetView)>,
}

impl RenderPipeline {
    pub fn new(gpu: &GpuContext) -> Result<Self> {
        let d = &gpu.device;

        let vs_fullscreen_bc = compile_shader(
            BLUR_KAWASE_HLSL,
            "blur_kawase.hlsl",
            "VSFullscreen",
            "vs_5_0",
        )?;
        let ps_downsample_bc = compile_shader(
            BLUR_KAWASE_HLSL,
            "blur_kawase.hlsl",
            "PSDownsample",
            "ps_5_0",
        )?;
        let ps_gaussian_h_bc =
            compile_shader(BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSGaussianH", "ps_5_0")?;
        let ps_gaussian_v_bc =
            compile_shader(BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSGaussianV", "ps_5_0")?;
        let ps_backdrop_bc =
            compile_shader(BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSBackdrop", "ps_5_0")?;
        let ps_blit_bc =
            compile_shader(BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSBlit", "ps_5_0")?;

        let vs_card_bc = compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "VSCard", "vs_5_0")?;
        let ps_card_bc = compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "PSCard", "ps_5_0")?;
        let vs_card_interior_bc =
            compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "VSCardInterior", "vs_5_0")?;
        let ps_card_interior_bc =
            compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "PSCardInterior", "ps_5_0")?;

        let vs_glass_bc =
            compile_shader(HUD_GLASS_HLSL, "hud_glass.hlsl", "VSGlassPanel", "vs_5_0")?;
        let ps_glass_bc =
            compile_shader(HUD_GLASS_HLSL, "hud_glass.hlsl", "PSGlassPanel", "ps_5_0")?;
        let vs_quad_bc =
            compile_shader(HUD_GLASS_HLSL, "hud_glass.hlsl", "VSTexturedQuad", "vs_5_0")?;
        let ps_quad_bc =
            compile_shader(HUD_GLASS_HLSL, "hud_glass.hlsl", "PSTexturedQuad", "ps_5_0")?;

        unsafe {
            let mut vs_fullscreen = None;
            d.CreateVertexShader(&vs_fullscreen_bc, None, Some(&mut vs_fullscreen))?;
            let mut ps_downsample = None;
            d.CreatePixelShader(&ps_downsample_bc, None, Some(&mut ps_downsample))?;
            let mut ps_gaussian_h = None;
            d.CreatePixelShader(&ps_gaussian_h_bc, None, Some(&mut ps_gaussian_h))?;
            let mut ps_gaussian_v = None;
            d.CreatePixelShader(&ps_gaussian_v_bc, None, Some(&mut ps_gaussian_v))?;
            let mut ps_backdrop = None;
            d.CreatePixelShader(&ps_backdrop_bc, None, Some(&mut ps_backdrop))?;
            let mut ps_blit = None;
            d.CreatePixelShader(&ps_blit_bc, None, Some(&mut ps_blit))?;

            let mut vs_card = None;
            d.CreateVertexShader(&vs_card_bc, None, Some(&mut vs_card))?;
            let mut ps_card = None;
            d.CreatePixelShader(&ps_card_bc, None, Some(&mut ps_card))?;
            let mut vs_card_interior = None;
            d.CreateVertexShader(&vs_card_interior_bc, None, Some(&mut vs_card_interior))?;
            let mut ps_card_interior = None;
            d.CreatePixelShader(&ps_card_interior_bc, None, Some(&mut ps_card_interior))?;

            let mut vs_glass_panel = None;
            d.CreateVertexShader(&vs_glass_bc, None, Some(&mut vs_glass_panel))?;
            let mut ps_glass_panel = None;
            d.CreatePixelShader(&ps_glass_bc, None, Some(&mut ps_glass_panel))?;
            let mut vs_textured_quad = None;
            d.CreateVertexShader(&vs_quad_bc, None, Some(&mut vs_textured_quad))?;
            let mut ps_textured_quad = None;
            d.CreatePixelShader(&ps_quad_bc, None, Some(&mut ps_textured_quad))?;

            // Premultiplied alpha blend state
            let premul_rt_blend = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut premul_desc = D3D11_BLEND_DESC::default();
            premul_desc.RenderTarget[0] = premul_rt_blend;
            let mut blend_premul = None;
            d.CreateBlendState(&premul_desc, Some(&mut blend_premul))?;

            // Opaque blend state for Dual-Kawase blur passes
            let mut opaque_desc = D3D11_BLEND_DESC::default();
            opaque_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: false.into(),
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            let mut blend_opaque = None;
            d.CreateBlendState(&opaque_desc, Some(&mut blend_opaque))?;

            // Rasterizer (no culling so SV_VertexID quads/triangles always draw cleanly)
            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            d.CreateRasterizerState(&rast_desc, Some(&mut rasterizer))?;

            // Depth disabled
            let ds_desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: false.into(),
                DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D11_COMPARISON_ALWAYS,
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut depth_stencil = None;
            d.CreateDepthStencilState(&ds_desc, Some(&mut depth_stencil))?;

            // Early-Z opaque interior write pass (front-to-back)
            let ds_write_desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D11_COMPARISON_LESS,
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut depth_write_less = None;
            d.CreateDepthStencilState(&ds_write_desc, Some(&mut depth_write_less))?;

            // Early-Z read-only test pass (backdrop + back-to-front card fringes/shadows)
            let ds_test_desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D11_COMPARISON_LESS,
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut depth_test_less = None;
            d.CreateDepthStencilState(&ds_test_desc, Some(&mut depth_test_less))?;

            // Linear clamp sampler
            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            d.CreateSamplerState(&samp_desc, Some(&mut sampler))?;

            // Shared dynamic constant buffer (128 bytes >= max cbuffer struct)
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 128,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cbuffer = None;
            d.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))?;

            let text = TextRenderer::new(gpu)?;

            Ok(Self {
                vs_fullscreen: vs_fullscreen.unwrap(),
                ps_downsample: ps_downsample.unwrap(),
                ps_gaussian_h: ps_gaussian_h.unwrap(),
                ps_gaussian_v: ps_gaussian_v.unwrap(),
                ps_backdrop: ps_backdrop.unwrap(),
                ps_blit: ps_blit.unwrap(),
                vs_card: vs_card.unwrap(),
                ps_card: ps_card.unwrap(),
                vs_card_interior: vs_card_interior.unwrap(),
                ps_card_interior: ps_card_interior.unwrap(),
                vs_glass_panel: vs_glass_panel.unwrap(),
                ps_glass_panel: ps_glass_panel.unwrap(),
                vs_textured_quad: vs_textured_quad.unwrap(),
                ps_textured_quad: ps_textured_quad.unwrap(),
                blend_premul: blend_premul.unwrap(),
                blend_opaque: blend_opaque.unwrap(),
                rasterizer: rasterizer.unwrap(),
                depth_stencil: depth_stencil.unwrap(),
                depth_write_less: depth_write_less.unwrap(),
                depth_test_less: depth_test_less.unwrap(),
                sampler: sampler.unwrap(),
                cbuffer: cbuffer.unwrap(),
                blur_targets: None,
                transient_rt: None,
                depth_target: None,
                text,
                card_order: Vec::with_capacity(64),
                visible_card_order: Vec::with_capacity(64),
                card_occluders: Vec::with_capacity(64),
                backbuffer_rtvs: Vec::with_capacity(4),
            })
        }
    }

    /// Drop cached swapchain backbuffer RTVs (must happen before `IDXGISwapChain::ResizeBuffers`).
    #[allow(dead_code)]
    pub fn invalidate_backbuffer_rtvs(&mut self) {
        self.backbuffer_rtvs.clear();
    }

    fn get_or_create_backbuffer_rtv(
        &mut self,
        device: &ID3D11Device,
        target_tex: &ID3D11Texture2D,
        target_w: u32,
        target_h: u32,
    ) -> Result<ID3D11RenderTargetView> {
        let key = target_tex.as_raw() as usize;
        if let Some((_, w, h, rtv)) = self.backbuffer_rtvs.iter().find(|(k, _, _, _)| *k == key) {
            if *w == target_w && *h == target_h {
                return Ok(rtv.clone());
            }
        }
        self.backbuffer_rtvs.retain(|(k, _, _, _)| *k != key);
        if self.backbuffer_rtvs.len() >= 8 {
            self.backbuffer_rtvs.remove(0);
        }
        unsafe {
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device.CreateRenderTargetView(target_tex, None, Some(&mut rtv))?;
            let rtv = rtv.unwrap();
            self.backbuffer_rtvs
                .push((key, target_w, target_h, rtv.clone()));
            Ok(rtv)
        }
    }

    /// Pre-allocate `BlurTargets` and `DepthTarget2D` during cold Frame 0 so Frame 1 of a
    /// 180Hz Mission Control burst never stalls on D3D11 resource creation & WDDM page-in.
    pub fn prewarm_motion_targets(&mut self, gpu: &GpuContext, logical_w: u32, logical_h: u32) {
        let lw = logical_w.max(1);
        let lh = logical_h.max(1);
        let recreate_blur = match &self.blur_targets {
            Some(bt) => bt.base_width != lw || bt.base_height != lh,
            None => true,
        };
        if recreate_blur {
            if let Ok(bt) = BlurTargets::new(&gpu.device, lw, lh) {
                self.blur_targets = Some(bt);
            }
        }
        let (depth_w, depth_h) = motion_surface_size(lw, lh);
        let recreate_depth = match &self.depth_target {
            Some(dt) => dt.width != depth_w || dt.height != depth_h,
            None => true,
        };
        if recreate_depth {
            if let Ok(dt) = DepthTarget2D::new(&gpu.device, depth_w, depth_h) {
                self.depth_target = Some(dt);
            }
        }
    }

    /// Release intermediate blur render targets, transient RT, depth target, and cached text textures when idle.
    #[allow(dead_code)]
    pub fn trim_idle_resources(&mut self) {
        self.backbuffer_rtvs.clear();
        self.blur_targets = None;
        self.transient_rt = None;
        self.depth_target = None;
        self.text.clear_cache();
    }

    pub fn render_scene(
        &mut self,
        gpu: &GpuContext,
        target_tex: &ID3D11Texture2D,
        scene: &RenderScene,
        textures: &dyn TextureProvider,
    ) -> Result<()> {
        self.render_scene_with_logical_size(gpu, target_tex, None, scene, textures)
    }

    /// Render `scene` into `target_tex`. When `logical_size` is `Some((lw, lh))` (e.g. rendering
    /// directly into the half-resolution DirectComposition motion swapchain scaled 2x by DWM),
    /// shader screen coordinates and occlusion culling stay in logical native pixels while the
    /// D3D11 viewport renders directly at `target_tex`'s physical resolution with zero full-res blit.
    pub fn render_scene_with_logical_size(
        &mut self,
        gpu: &GpuContext,
        target_tex: &ID3D11Texture2D,
        logical_size: Option<(u32, u32)>,
        scene: &RenderScene,
        textures: &dyn TextureProvider,
    ) -> Result<()> {
        unsafe {
            let mut tex_desc = Default::default();
            target_tex.GetDesc(&mut tex_desc);
            let target_w = tex_desc.Width.max(1);
            let target_h = tex_desc.Height.max(1);
            let (logical_w, logical_h) = logical_size
                .map(|(w, h)| (w.max(1), h.max(1)))
                .unwrap_or((target_w, target_h));
            let screen_size = [logical_w as f32, logical_h as f32];

            let target_rtv =
                self.get_or_create_backbuffer_rtv(&gpu.device, target_tex, target_w, target_h)?;

            let ctx = &gpu.context;

            // Set common IA/RS/DS/Sampler/CB state
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.RSSetState(&self.rasterizer);
            ctx.OMSetDepthStencilState(&self.depth_stencil, 0);
            let samplers = [Some(self.sampler.clone())];
            ctx.PSSetSamplers(0, Some(&samplers));
            let cbs = [Some(self.cbuffer.clone())];
            ctx.VSSetConstantBuffers(0, Some(&cbs));
            ctx.PSSetConstantBuffers(0, Some(&cbs));

            // 2. Separable Gaussian frosted blur when backdrop or frosted glass panels are active.
            // Always size BlurTargets to `logical_w x logical_h` so switching between Native and
            // half-res Motion swapchains shares one cached blur pyramid without reallocating.
            let has_glass_panel = scene.hud_panel.is_some() || scene.preview_panel.is_some();
            let need_blur = scene.backdrop_alpha > 0.001 || has_glass_panel;
            let force_deep = scene.backdrop_alpha <= 0.001 && has_glass_panel;

            let mut blur_plan: Option<ProgressiveBlurPlan> = None;
            let mut backdrop_source_srv: Option<ID3D11ShaderResourceView> = None;
            if need_blur {
                let source_tex = if scene.backdrop_alpha > 0.001 {
                    textures.wallpaper().or_else(|| textures.backdrop())
                } else {
                    textures.backdrop()
                };
                if let Some(backdrop_tex) = source_tex {
                    backdrop_source_srv = Some(backdrop_tex.srv.clone());
                    let recreate = match &self.blur_targets {
                        Some(bt) => bt.base_width != logical_w || bt.base_height != logical_h,
                        None => true,
                    };
                    if recreate {
                        self.blur_targets =
                            Some(BlurTargets::new(&gpu.device, logical_w, logical_h)?);
                    }
                    if self.blur_targets.is_some() {
                        let backdrop_gen = textures.backdrop_generation();
                        let plan = self.run_gaussian_frosted_blur(
                            ctx,
                            backdrop_tex,
                            backdrop_gen,
                            scene.blur_strength,
                            force_deep,
                            has_glass_panel,
                        )?;
                        blur_plan = Some(plan);
                    }
                }
            }
            let has_blurred = blur_plan.is_some();
            let opaque_backdrop = scene.backdrop_alpha >= 0.999 && has_blurred;

            // Only use internal transient_rt when caller renders into a native-size offscreen
            // texture directly (e.g. gpu_verify); when rendering into the dedicated half-res DComp
            // motion swapchain (`target_w < logical_w`), skip the redundant blit completely.
            let use_transient = target_w == logical_w
                && target_h == logical_h
                && should_use_half_res_transient(scene, target_w, target_h);
            let (active_rtv, active_w, active_h) = if use_transient {
                let (scaled_w, scaled_h) = motion_surface_size(target_w, target_h);
                let recreate_transient = match &self.transient_rt {
                    Some(tr) => tr.width != scaled_w || tr.height != scaled_h,
                    None => true,
                };
                if recreate_transient {
                    self.transient_rt = Some(RenderTarget2D::new(&gpu.device, scaled_w, scaled_h)?);
                }
                if let Some(tr) = &self.transient_rt {
                    (tr.rtv.clone(), tr.width, tr.height)
                } else {
                    (target_rtv.clone(), target_w, target_h)
                }
            } else {
                (target_rtv.clone(), target_w, target_h)
            };

            // Pre-sort & CPU-cull window cards before binding main RT so we know whether to
            // engage Hardware Early-Z (>= 2 visible cards) to crush overlapping card overdraw.
            self.card_order.clear();
            self.card_order.extend(0..scene.window_cards.len());
            self.card_order
                .sort_by_key(|&idx| scene.window_cards[idx].z_index);

            cull_occluded_cards(
                &scene.window_cards,
                &self.card_order,
                gpu.monitor.scale_factor,
                logical_w,
                logical_h,
                |card| {
                    textures
                        .window_texture(card.hwnd)
                        .is_some_and(|t| t.has_alpha_mask)
                },
                &mut self.card_occluders,
                &mut self.visible_card_order,
            );

            let use_early_z = self.visible_card_order.len() >= 2 && scene.backdrop_alpha >= 0.999;
            let active_dsv: Option<ID3D11DepthStencilView> = if use_early_z {
                let recreate_depth = match &self.depth_target {
                    Some(dt) => dt.width != active_w || dt.height != active_h,
                    None => true,
                };
                if recreate_depth {
                    self.depth_target = Some(DepthTarget2D::new(&gpu.device, active_w, active_h)?);
                }
                self.depth_target.as_ref().map(|dt| dt.dsv.clone())
            } else {
                None
            };

            // Bind active render target (and depth target when Early-Z is enabled).
            let rtvs = [Some(active_rtv.clone())];
            ctx.OMSetRenderTargets(Some(&rtvs), active_dsv.as_ref());
            if let Some(ref dsv) = active_dsv {
                ctx.ClearDepthStencilView(dsv, D3D11_CLEAR_DEPTH.0 as u32, 1.0, 0);
            }
            if !opaque_backdrop {
                ctx.ClearRenderTargetView(&active_rtv, &[0.0, 0.0, 0.0, 0.0]);
            }
            ctx.OMSetBlendState(&self.blend_premul, None, 0xFFFFFFFF);
            set_viewport(ctx, active_w, active_h);

            // 2b. Early-Z Pass A (Front-to-Back): draw strictly-opaque inscribed interiors of
            // mipmapped/solid cards with `blend_opaque` + `DepthWriteMask = ALL`, so Intel UHD
            // hardware Early-Z rejects all occluded lower-card pixels and covered backdrop pixels.
            let vis_count = self.visible_card_order.len();
            if active_dsv.is_some() && vis_count >= 2 {
                ctx.OMSetBlendState(&self.blend_opaque, None, 0xFFFFFFFF);
                ctx.OMSetDepthStencilState(&self.depth_write_less, 0);
                ctx.VSSetShader(&self.vs_card_interior, None);
                ctx.PSSetShader(&self.ps_card_interior, None);
                let denom = (vis_count + 2) as f32;
                for pos in (0..vis_count).rev() {
                    let idx = self.visible_card_order[pos];
                    let card = &scene.window_cards[idx];
                    if card.alpha < 0.999 {
                        continue;
                    }
                    let win_tex = textures.window_texture(card.hwnd);
                    if win_tex.is_some_and(|t| {
                        t.has_alpha_mask || GpuContext::mip_levels_for_size(t.width, t.height) <= 1
                    }) {
                        continue;
                    }
                    let inset = card_early_z_inset(card.corner_radius);
                    if card.rect.w <= inset * 2.0 + 4.0 || card.rect.h <= inset * 2.0 + 4.0 {
                        continue;
                    }
                    let z_depth = 1.0 - (pos as f32 + 1.0) / denom;
                    set_viewport_min_depth(ctx, active_w, active_h, z_depth);
                    let params = CardParams {
                        rect_px: [card.rect.x, card.rect.y, card.rect.w, card.rect.h],
                        screen_size,
                        corner_radius: inset,
                        alpha: 1.0,
                        shadow_strength: 0.0,
                        elevation: 0.0,
                        highlight: 0.0,
                        dim: card.dim,
                        has_texture: if win_tex.is_some() { 1.0 } else { 0.0 },
                        use_tex_alpha: 0.0,
                        shadow_scale: 1.0,
                        dpi_scale: gpu.monitor.scale_factor,
                    };
                    update_cbuffer(ctx, &self.cbuffer, &params)?;
                    if let Some(wt) = win_tex {
                        let srvs = [Some(wt.srv.clone())];
                        ctx.PSSetShaderResources(0, Some(&srvs));
                    } else {
                        unbind_srv0(ctx);
                    }
                    ctx.Draw(6, 0);
                    unbind_srv0(ctx);
                }
                ctx.OMSetBlendState(&self.blend_premul, None, 0xFFFFFFFF);
                ctx.OMSetDepthStencilState(&self.depth_test_less, 0);
            }

            // 3. Mission Control blurred + dimmed backdrop (at depth 0.999 when Early-Z is active
            // so pixels covered by opaque card interiors skip PSBackdrop completely up to ~998 cards).
            if scene.backdrop_alpha > 0.001 {
                if active_dsv.is_some() {
                    set_viewport_min_depth(ctx, active_w, active_h, 0.999);
                    ctx.OMSetDepthStencilState(&self.depth_test_less, 0);
                }
                if let (Some(plan), Some(bt), Some(sharp_srv)) =
                    (blur_plan, &self.blur_targets, &backdrop_source_srv)
                {
                    let (srv_a, inv_a) = resolve_blur_level(plan.level_a, sharp_srv, bt);
                    let (srv_b, inv_b) = resolve_blur_level(plan.level_b, sharp_srv, bt);
                    let params = BlurParams {
                        texel_size: inv_a,
                        offset: plan.blend,
                        backdrop_dim: scene.backdrop_dim,
                        backdrop_alpha: scene.backdrop_alpha,
                        texel_size_b: inv_b,
                        glass_t: plan.glass_t,
                    };
                    update_cbuffer(ctx, &self.cbuffer, &params)?;
                    ctx.VSSetShader(&self.vs_fullscreen, None);
                    ctx.PSSetShader(&self.ps_backdrop, None);
                    let srvs = [Some(srv_a), Some(srv_b)];
                    ctx.PSSetShaderResources(0, Some(&srvs));
                    if opaque_backdrop {
                        ctx.OMSetBlendState(&self.blend_opaque, None, 0xFFFFFFFF);
                    }
                    ctx.Draw(3, 0);
                    if opaque_backdrop {
                        ctx.OMSetBlendState(&self.blend_premul, None, 0xFFFFFFFF);
                    }
                    let none_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                    ctx.PSSetShaderResources(0, Some(&none_srvs));
                } else {
                    self.draw_quad(
                        ctx,
                        RectF::new(0.0, 0.0, screen_size[0], screen_size[1]),
                        screen_size,
                        0.0,
                        scene.backdrop_alpha,
                        [0.035, 0.040, 0.055, scene.backdrop_dim.clamp(0.45, 0.92)],
                        false,
                        None,
                    )?;
                }
                if active_dsv.is_some() {
                    set_viewport(ctx, active_w, active_h);
                    ctx.OMSetDepthStencilState(&self.depth_stencil, 0);
                }
            }

            // 4. Frosted glass panels (HUD pill + hover preview tray)
            if let Some(panel) = &scene.hud_panel {
                self.draw_glass_panel(ctx, panel, screen_size, has_blurred)?;
            }
            if let Some(panel) = &scene.preview_panel {
                self.draw_glass_panel(ctx, panel, screen_size, has_blurred)?;
            }

            // 5. Window cards sorted by ascending z_index (back-to-front fringes, shadows, and
            // translucent cards; Early-Z rejects already-filled opaque interiors and occluded pixels).
            let early_z_denom = (vis_count + 2) as f32;
            for i in 0..vis_count {
                let idx = self.visible_card_order[i];
                let card = &scene.window_cards[idx];
                if card.alpha <= 0.001 || card.rect.w <= 0.5 || card.rect.h <= 0.5 {
                    continue;
                }

                if active_dsv.is_some() {
                    let z_depth = 1.0 - (i as f32 + 1.0) / early_z_denom;
                    set_viewport_min_depth(ctx, active_w, active_h, z_depth);
                    ctx.OMSetDepthStencilState(&self.depth_test_less, 0);
                }

                let win_tex = textures.window_texture(card.hwnd);
                let params = CardParams {
                    rect_px: [card.rect.x, card.rect.y, card.rect.w, card.rect.h],
                    screen_size,
                    corner_radius: card.corner_radius,
                    alpha: card.alpha,
                    shadow_strength: card.shadow_strength,
                    elevation: card.elevation,
                    highlight: card.highlight,
                    dim: card.dim,
                    has_texture: if win_tex.is_some() { 1.0 } else { 0.0 },
                    use_tex_alpha: if win_tex.is_some_and(|t| t.has_alpha_mask) {
                        1.0
                    } else {
                        0.0
                    },
                    shadow_scale: card.shadow_scale,
                    dpi_scale: gpu.monitor.scale_factor,
                };
                update_cbuffer(ctx, &self.cbuffer, &params)?;
                ctx.VSSetShader(&self.vs_card, None);
                ctx.PSSetShader(&self.ps_card, None);
                if let Some(wt) = win_tex {
                    let srvs = [Some(wt.srv.clone())];
                    ctx.PSSetShaderResources(0, Some(&srvs));
                } else {
                    unbind_srv0(ctx);
                }
                ctx.Draw(6, 0);
                unbind_srv0(ctx);

                // Keep Early-Z depth test enabled across placeholder icons & title pills using a
                // midpoint depth strictly in front of card `i`'s own Pass A interior and strictly
                // behind every higher-Z card `j > i` so lower-Z labels never overwrite upper cards.
                if active_dsv.is_some() {
                    let mid_depth = 1.0 - (i as f32 + 1.5) / early_z_denom;
                    set_viewport_min_depth(ctx, active_w, active_h, mid_depth);
                    ctx.OMSetDepthStencilState(&self.depth_test_less, 0);
                }

                // Placeholder centered app icon (~48dp) while async capture hasn't arrived
                if win_tex.is_none() {
                    if let Some(icon_tex) = textures.app_icon(&card.app_id) {
                        let max_side = card.rect.w.min(card.rect.h) * 0.45;
                        let icon_side = gpu.monitor.dp(48.0).min(max_side).max(16.0);
                        let c = card.rect.center();
                        let icon_rect = RectF::from_center(c.x, c.y, icon_side, icon_side);
                        self.draw_quad(
                            ctx,
                            icon_rect,
                            screen_size,
                            0.0,
                            card.alpha * 0.92,
                            [1.0, 1.0, 1.0, 1.0],
                            false,
                            Some(&icon_tex.srv),
                        )?;
                    }
                }

                // Window label pill: centered frosted pill on hovered Mission Control card,
                // or bottom dark translucent title pill in Alt+Tab hover preview.
                if card.show_title_pill && card.title_alpha > 0.02 {
                    let pill_alpha = card.alpha * card.title_alpha;
                    if card.center_label {
                        if !card.app_name.is_empty() {
                            let font_px = gpu.monitor.dp(16.5);
                            let max_text_w =
                                quantize_text_width(card.rect.w - gpu.monitor.dp(36.0));
                            if let Some(label_tex) = self.text.render_label(
                                gpu,
                                &card.app_name,
                                font_px,
                                max_text_w,
                                true,
                                [0.08, 0.09, 0.12, 1.0],
                            ) {
                                let pad_x = gpu.monitor.dp(18.0);
                                let pad_y = gpu.monitor.dp(8.0);
                                let pill_w = (label_tex.width as f32 + pad_x * 2.0)
                                    .min((card.rect.w - gpu.monitor.dp(12.0)).max(24.0));
                                let pill_h = label_tex.height as f32 + pad_y * 2.0;
                                let center = card.rect.center();
                                let pill_rect = RectF::from_center(center.x, center.y, pill_w, pill_h);
                                let pill_radius = gpu.monitor.dp(8.0).min(pill_h * 0.5);

                                self.draw_quad(
                                    ctx,
                                    pill_rect,
                                    screen_size,
                                    pill_radius,
                                    pill_alpha,
                                    [0.95, 0.96, 0.99, 0.88],
                                    false,
                                    None,
                                )?;

                                let text_w = (label_tex.width as f32)
                                    .min((pill_w - gpu.monitor.dp(8.0)).max(1.0));
                                let text_rect = RectF::from_center(
                                    center.x,
                                    center.y,
                                    text_w,
                                    label_tex.height as f32,
                                );
                                self.draw_quad(
                                    ctx,
                                    text_rect,
                                    screen_size,
                                    0.0,
                                    pill_alpha,
                                    [1.0, 1.0, 1.0, 1.0],
                                    true,
                                    Some(&label_tex.srv),
                                )?;
                            }
                        }
                    } else if !card.title.is_empty() {
                        let font_px = gpu.monitor.dp(12.5);
                        let max_text_w = quantize_text_width(card.rect.w - gpu.monitor.dp(28.0));
                        if let Some(label_tex) = self.text.render_label(
                            gpu,
                            &card.title,
                            font_px,
                            max_text_w,
                            false,
                            [0.97, 0.98, 1.0, 1.0],
                        ) {
                            let pad_x = gpu.monitor.dp(10.0);
                            let pad_y = gpu.monitor.dp(4.0);
                            let pill_w = (label_tex.width as f32 + pad_x * 2.0)
                                .min(card.rect.w - gpu.monitor.dp(12.0));
                            let pill_h = label_tex.height as f32 + pad_y * 2.0;
                            let cx = card.rect.center().x;
                            let bottom_margin = gpu.monitor.dp(10.0);
                            let cy = card.rect.bottom() - bottom_margin - pill_h * 0.5;
                            let pill_rect = RectF::from_center(cx, cy, pill_w, pill_h);

                            self.draw_quad(
                                ctx,
                                pill_rect,
                                screen_size,
                                pill_h * 0.5,
                                pill_alpha,
                                [0.055, 0.065, 0.090, 0.82],
                                false,
                                None,
                            )?;

                            let text_rect = RectF::from_center(
                                cx,
                                cy,
                                label_tex.width as f32,
                                label_tex.height as f32,
                            );
                            self.draw_quad(
                                ctx,
                                text_rect,
                                screen_size,
                                0.0,
                                pill_alpha,
                                [1.0, 1.0, 1.0, 1.0],
                                true,
                                Some(&label_tex.srv),
                            )?;
                        }
                    }
                }

                if active_dsv.is_some() {
                    set_viewport(ctx, active_w, active_h);
                    ctx.OMSetDepthStencilState(&self.depth_stencil, 0);
                }
            }

            // 6. Alt+Tab HUD icons
            for icon in &scene.hud_icons {
                if icon.alpha <= 0.001 {
                    continue;
                }

                if icon.highlight_alpha > 0.01 {
                    let tile_alpha = if icon.is_selected { 0.24 } else { 0.14 };
                    self.draw_quad(
                        ctx,
                        icon.rect,
                        screen_size,
                        gpu.monitor.dp(12.0),
                        icon.alpha * icon.highlight_alpha,
                        [1.0, 1.0, 1.0, tile_alpha],
                        false,
                        None,
                    )?;
                }

                if icon.is_previous_foreground {
                    let stroke_alpha = if icon.is_selected || icon.is_hovered {
                        0.92
                    } else {
                        0.78
                    };
                    self.draw_dashed_rect(
                        ctx,
                        icon.rect,
                        screen_size,
                        gpu.monitor.dp(12.0),
                        icon.alpha,
                        [0.88, 0.94, 1.0, stroke_alpha],
                        gpu.monitor.dp(1.6),
                        gpu.monitor.dp(8.0),
                    )?;
                }

                if let Some(icon_tex) = textures.app_icon(&icon.app_id) {
                    self.draw_quad(
                        ctx,
                        icon.icon_rect,
                        screen_size,
                        0.0,
                        icon.alpha,
                        [1.0, 1.0, 1.0, 1.0],
                        false,
                        Some(&icon_tex.srv),
                    )?;
                }

                if icon.window_count > 1 {
                    let count_str = icon.window_count.to_string();
                    let font_px = gpu.monitor.dp(10.5);
                    if let Some(num_tex) = self.text.render_label(
                        gpu,
                        &count_str,
                        font_px,
                        gpu.monitor.dp(32.0),
                        true,
                        [1.0, 1.0, 1.0, 1.0],
                    ) {
                        let pill_h = (num_tex.height as f32 + gpu.monitor.dp(2.0))
                            .max(gpu.monitor.dp(16.0));
                        let pill_w =
                            (num_tex.width as f32 + gpu.monitor.dp(8.0)).max(pill_h);
                        let cx = icon.icon_rect.right() - pill_w * 0.25;
                        let cy = icon.icon_rect.bottom() - pill_h * 0.25;
                        let pill_rect = RectF::from_center(cx, cy, pill_w, pill_h);

                        self.draw_quad(
                            ctx,
                            pill_rect,
                            screen_size,
                            pill_h * 0.5,
                            icon.alpha,
                            [0.20, 0.52, 0.96, 0.95],
                            false,
                            None,
                        )?;
                        let text_rect = RectF::from_center(
                            cx,
                            cy,
                            num_tex.width as f32,
                            num_tex.height as f32,
                        );
                        self.draw_quad(
                            ctx,
                            text_rect,
                            screen_size,
                            0.0,
                            icon.alpha,
                            [1.0, 1.0, 1.0, 1.0],
                            true,
                            Some(&num_tex.srv),
                        )?;
                    }
                }

                if icon.is_foreground {
                    let dot_cx = icon.icon_rect.center().x;
                    let dot_cy = icon.icon_rect.bottom() + gpu.monitor.dp(6.5);
                    let glow_size = gpu.monitor.dp(9.0);
                    let glow_rect = RectF::from_center(dot_cx, dot_cy, glow_size, glow_size);
                    self.draw_quad(
                        ctx,
                        glow_rect,
                        screen_size,
                        glow_size * 0.5,
                        icon.alpha,
                        [0.35, 0.72, 1.0, 0.35],
                        false,
                        None,
                    )?;
                    let dot_size = gpu.monitor.dp(5.5);
                    let dot_rect = RectF::from_center(dot_cx, dot_cy, dot_size, dot_size);
                    self.draw_quad(
                        ctx,
                        dot_rect,
                        screen_size,
                        gpu.monitor.dp(2.75),
                        icon.alpha,
                        [0.92, 0.96, 1.0, 0.96],
                        false,
                        None,
                    )?;
                }

                if (icon.is_selected || icon.is_hovered) && !icon.app_name.is_empty() {
                    let font_px = gpu.monitor.dp(13.0);
                    let max_w = gpu.monitor.dp(180.0);
                    if let Some(label_tex) = self.text.render_label(
                        gpu,
                        &icon.app_name,
                        font_px,
                        max_w,
                        icon.is_selected,
                        [0.97, 0.98, 1.0, 1.0],
                    ) {
                        let cx = icon.rect.center().x;
                        let top_y = icon.rect.bottom() + gpu.monitor.dp(5.0);
                        let text_w = label_tex.width as f32;
                        let text_h = label_tex.height as f32;
                        let fits_in_panel = scene.hud_panel.as_ref().is_some_and(|p| {
                            top_y + text_h <= p.rect.bottom() - gpu.monitor.dp(2.0)
                        });

                        if !fits_in_panel {
                            let pad_x = gpu.monitor.dp(10.0);
                            let pad_y = gpu.monitor.dp(3.0);
                            let pill_h = text_h + pad_y * 2.0;
                            let pill_rect = RectF::from_center(
                                cx,
                                top_y + pill_h * 0.5,
                                text_w + pad_x * 2.0,
                                pill_h,
                            );
                            self.draw_quad(
                                ctx,
                                pill_rect,
                                screen_size,
                                pill_h * 0.5,
                                icon.alpha,
                                [0.07, 0.08, 0.11, 0.85],
                                false,
                                None,
                            )?;
                            let text_rect =
                                RectF::from_center(cx, pill_rect.center().y, text_w, text_h);
                            self.draw_quad(
                                ctx,
                                text_rect,
                                screen_size,
                                0.0,
                                icon.alpha,
                                [1.0, 1.0, 1.0, 1.0],
                                true,
                                Some(&label_tex.srv),
                            )?;
                        } else {
                            let text_rect =
                                RectF::from_center(cx, top_y + text_h * 0.5, text_w, text_h);
                            self.draw_quad(
                                ctx,
                                text_rect,
                                screen_size,
                                0.0,
                                icon.alpha,
                                [1.0, 1.0, 1.0, 1.0],
                                true,
                                Some(&label_tex.srv),
                            )?;
                        }
                    }
                }
            }

            // 7. Mission Control compact group badges (28dp app icon + tiny 14dp count badge when stacked)
            for badge in &scene.group_badges {
                if badge.alpha <= 0.001 {
                    continue;
                }

                let icon_rect = if badge.icon_rect.w > 1.0 && badge.icon_rect.h > 1.0 {
                    badge.icon_rect
                } else {
                    let s = gpu.monitor.dp(28.0);
                    RectF::from_center(
                        badge.label_center.x,
                        badge.label_center.y - s * 0.75,
                        s,
                        s,
                    )
                };

                if let Some(icon_tex) = textures.app_icon(&badge.app_id) {
                    self.draw_quad(
                        ctx,
                        icon_rect,
                        screen_size,
                        0.0,
                        badge.alpha,
                        [1.0, 1.0, 1.0, 1.0],
                        false,
                        Some(&icon_tex.srv),
                    )?;
                }

                if badge.window_count > 1 {
                    let count_str = badge.window_count.to_string();
                    let badge_d = gpu.monitor.dp(14.0);
                    let badge_w = if badge.window_count >= 10 {
                        badge_d + gpu.monitor.dp(4.0)
                    } else {
                        badge_d
                    };
                    let cx = icon_rect.right() - badge_w * 0.15;
                    let cy = icon_rect.bottom() - badge_d * 0.15;
                    let count_rect = RectF::from_center(cx, cy, badge_w, badge_d);

                    self.draw_quad(
                        ctx,
                        count_rect,
                        screen_size,
                        badge_d * 0.5,
                        badge.alpha,
                        [0.18, 0.50, 0.99, 0.96],
                        false,
                        None,
                    )?;

                    if let Some(num_tex) = self.text.render_label(
                        gpu,
                        &count_str,
                        gpu.monitor.dp(9.5),
                        gpu.monitor.dp(24.0),
                        true,
                        [1.0, 1.0, 1.0, 1.0],
                    ) {
                        let text_rect = RectF::from_center(
                            cx,
                            cy,
                            num_tex.width as f32,
                            num_tex.height as f32,
                        );
                        self.draw_quad(
                            ctx,
                            text_rect,
                            screen_size,
                            0.0,
                            badge.alpha,
                            [1.0, 1.0, 1.0, 1.0],
                            true,
                            Some(&num_tex.srv),
                        )?;
                    }
                }
            }

            // 8. If rendered at half-res during Mission Control motion, blit onto the native backbuffer
            if use_transient {
                if let Some(tr) = &self.transient_rt {
                    unbind_srv0(ctx);
                    let final_rtvs = [Some(target_rtv.clone())];
                    ctx.OMSetRenderTargets(Some(&final_rtvs), None);
                    set_viewport(ctx, target_w, target_h);
                    ctx.OMSetBlendState(&self.blend_opaque, None, 0xFFFFFFFF);
                    ctx.VSSetShader(&self.vs_fullscreen, None);
                    ctx.PSSetShader(&self.ps_blit, None);
                    let srvs = [Some(tr.srv.clone())];
                    ctx.PSSetShaderResources(0, Some(&srvs));
                    ctx.Draw(3, 0);
                }
            }

            // Cleanly unbind RTV and SRV before Present
            unbind_srv0(ctx);
            ctx.OMSetRenderTargets(None, None);
        }

        Ok(())
    }

    unsafe fn run_gaussian_frosted_blur(
        &mut self,
        ctx: &ID3D11DeviceContext,
        backdrop: &GpuTexture,
        backdrop_gen: u64,
        blur_strength: f32,
        force_deep: bool,
        need_eighth_for_glass: bool,
    ) -> Result<ProgressiveBlurPlan> {
        let effective_strength = if force_deep {
            blur_strength.max(0.85).clamp(0.0, 1.0)
        } else {
            blur_strength.clamp(0.0, 1.0)
        };
        let sigma_full = 42.0 * effective_strength.powf(1.55);

        if !force_deep && !need_eighth_for_glass && effective_strength <= 0.005 {
            return Ok(ProgressiveBlurPlan {
                sigma_full,
                glass_t: effective_strength,
                run_half: None,
                run_quarter: None,
                run_eighth: None,
                level_a: BlurLevel::Sharp,
                level_b: BlurLevel::Sharp,
                blend: 0.0,
            });
        }

        // Smoothly cross-fade through the fixed cached pyramid (Sharp -> Half -> Quarter -> Eighth)
        // so animated Win+Tab entry/exit never re-runs costly Half-res Gaussian passes per frame.
        let (level_a, level_b, blend) = if force_deep {
            (BlurLevel::Eighth, BlurLevel::Eighth, 0.0)
        } else if effective_strength <= 0.005 {
            (BlurLevel::Sharp, BlurLevel::Sharp, 0.0)
        } else if effective_strength <= 0.25 {
            (
                BlurLevel::Sharp,
                BlurLevel::Half,
                smoothstep01((effective_strength - 0.005) / 0.245),
            )
        } else if effective_strength <= 0.55 {
            (
                BlurLevel::Half,
                BlurLevel::Quarter,
                smoothstep01((effective_strength - 0.25) / 0.30),
            )
        } else if effective_strength <= 0.85 {
            (
                BlurLevel::Quarter,
                BlurLevel::Eighth,
                smoothstep01((effective_strength - 0.55) / 0.30),
            )
        } else {
            (BlurLevel::Eighth, BlurLevel::Eighth, 0.0)
        };
        let plan = ProgressiveBlurPlan {
            sigma_full,
            glass_t: effective_strength,
            run_half: None,
            run_quarter: None,
            run_eighth: None,
            level_a,
            level_b,
            blend,
        };

        let need_half = matches!(level_a, BlurLevel::Half) || matches!(level_b, BlurLevel::Half);
        let need_quarter =
            matches!(level_a, BlurLevel::Quarter) || matches!(level_b, BlurLevel::Quarter);
        let need_eighth = need_eighth_for_glass
            || matches!(level_a, BlurLevel::Eighth)
            || matches!(level_b, BlurLevel::Eighth);

        let (
            cache_key,
            need_downsample,
            mut half_downsampled,
            mut half_blurred,
            mut quarter_blurred,
            mut eighth_blurred,
        ) = {
            let bt = self.blur_targets.as_ref().unwrap();
            let key = BlurCacheKey {
                source_ptr: backdrop.texture.as_raw() as usize,
                source_gen: backdrop_gen,
                source_w: backdrop.width,
                source_h: backdrop.height,
                target_w: bt.base_width,
                target_h: bt.base_height,
            };
            if bt.cached_key == Some(key) {
                (
                    key,
                    false,
                    bt.half_downsampled,
                    bt.half_blurred,
                    bt.quarter_blurred,
                    bt.eighth_blurred,
                )
            } else {
                (key, true, false, false, false, false)
            }
        };

        let need_half_downsample = need_half && !half_downsampled;
        let run_half = need_half && !half_blurred;
        let run_quarter = need_quarter && !quarter_blurred;
        let run_eighth = need_eighth && !eighth_blurred;

        if !need_downsample && !need_half_downsample && !run_half && !run_quarter && !run_eighth {
            return Ok(plan);
        }

        let bt = self.blur_targets.as_ref().unwrap();
        ctx.OMSetBlendState(&self.blend_opaque, None, 0xFFFFFFFF);
        ctx.VSSetShader(&self.vs_fullscreen, None);

        // Downsample the unblurred pyramid ONCE per backdrop generation so coarser tiers always
        // read unblurred parents. For Alt+Tab (`force_deep`, Eighth-only), skip the 1280x764 Half
        // downsample pass and downsample directly into Quarter -> Eighth.
        if need_downsample {
            if force_deep && !need_half {
                self.blur_pass(
                    ctx,
                    &self.ps_downsample,
                    &backdrop.srv,
                    backdrop.width,
                    backdrop.height,
                    &bt.quarter,
                    0.5,
                )?;
                self.blur_pass(
                    ctx,
                    &self.ps_downsample,
                    &bt.quarter.srv,
                    bt.quarter.width,
                    bt.quarter.height,
                    &bt.eighth,
                    0.5,
                )?;
            } else {
                self.blur_pass(
                    ctx,
                    &self.ps_downsample,
                    &backdrop.srv,
                    backdrop.width,
                    backdrop.height,
                    &bt.half_a,
                    0.5,
                )?;
                half_downsampled = true;
                self.blur_pass(
                    ctx,
                    &self.ps_downsample,
                    &bt.half_a.srv,
                    bt.half_a.width,
                    bt.half_a.height,
                    &bt.quarter,
                    0.5,
                )?;
                self.blur_pass(
                    ctx,
                    &self.ps_downsample,
                    &bt.quarter.srv,
                    bt.quarter.width,
                    bt.quarter.height,
                    &bt.eighth,
                    0.5,
                )?;
            }
        } else if need_half_downsample {
            self.blur_pass(
                ctx,
                &self.ps_downsample,
                &backdrop.srv,
                backdrop.width,
                backdrop.height,
                &bt.half_a,
                0.5,
            )?;
            half_downsampled = true;
        }

        if run_half {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.half_a.srv,
                bt.half_a.width,
                bt.half_a.height,
                &bt.half_b,
                1.6,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.half_b.srv,
                bt.half_b.width,
                bt.half_b.height,
                &bt.half_a,
                1.6,
            )?;
            half_blurred = true;
        }

        if run_quarter {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.quarter.srv,
                bt.quarter.width,
                bt.quarter.height,
                &bt.quarter_b,
                2.4,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.quarter_b.srv,
                bt.quarter_b.width,
                bt.quarter_b.height,
                &bt.quarter,
                2.4,
            )?;
            quarter_blurred = true;
        }

        if run_eighth {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.eighth.srv,
                bt.eighth.width,
                bt.eighth.height,
                &bt.eighth_b,
                4.08,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.eighth_b.srv,
                bt.eighth_b.width,
                bt.eighth_b.height,
                &bt.eighth,
                4.08,
            )?;
            eighth_blurred = true;
        }

        unbind_srv0(ctx);
        ctx.OMSetRenderTargets(None, None);
        if let Some(bt) = self.blur_targets.as_mut() {
            bt.cached_key = Some(cache_key);
            bt.half_downsampled = half_downsampled;
            bt.half_blurred = half_blurred;
            bt.quarter_blurred = quarter_blurred;
            bt.eighth_blurred = eighth_blurred;
        }
        Ok(plan)
    }

    unsafe fn blur_pass(
        &self,
        ctx: &ID3D11DeviceContext,
        ps: &ID3D11PixelShader,
        src_srv: &ID3D11ShaderResourceView,
        src_w: u32,
        src_h: u32,
        dst: &RenderTarget2D,
        offset: f32,
    ) -> Result<()> {
        unbind_srv0(ctx);
        let rtvs = [Some(dst.rtv.clone())];
        ctx.OMSetRenderTargets(Some(&rtvs), None);
        set_viewport(ctx, dst.width, dst.height);

        let params = BlurParams {
            texel_size: [1.0 / src_w.max(1) as f32, 1.0 / src_h.max(1) as f32],
            offset,
            backdrop_dim: 0.0,
            backdrop_alpha: 1.0,
            texel_size_b: [0.0, 0.0],
            glass_t: 0.0,
        };
        update_cbuffer(ctx, &self.cbuffer, &params)?;

        ctx.PSSetShader(ps, None);
        let srvs = [Some(src_srv.clone())];
        ctx.PSSetShaderResources(0, Some(&srvs));
        ctx.Draw(3, 0);
        Ok(())
    }

    unsafe fn draw_glass_panel(
        &self,
        ctx: &ID3D11DeviceContext,
        panel: &GlassPanelPose,
        screen_size: [f32; 2],
        has_blurred: bool,
    ) -> Result<()> {
        if panel.alpha <= 0.001 || panel.rect.w <= 0.5 || panel.rect.h <= 0.5 {
            return Ok(());
        }

        let params = GlassParams {
            rect_px: [panel.rect.x, panel.rect.y, panel.rect.w, panel.rect.h],
            screen_size,
            corner_radius: panel.corner_radius,
            alpha: panel.alpha,
            tint_rgba: panel.tint_rgba,
            border_rgba: panel.border_rgba,
            shadow_strength: panel.shadow_strength,
            blur_strength: panel.blur_strength,
            has_backdrop: if has_blurred { 1.0 } else { 0.0 },
            _pad0: 0.0,
        };
        update_cbuffer(ctx, &self.cbuffer, &params)?;

        ctx.VSSetShader(&self.vs_glass_panel, None);
        ctx.PSSetShader(&self.ps_glass_panel, None);
        if has_blurred {
            if let Some(bt) = &self.blur_targets {
                let srvs = [Some(bt.eighth.srv.clone())];
                ctx.PSSetShaderResources(0, Some(&srvs));
            }
        } else {
            unbind_srv0(ctx);
        }
        ctx.Draw(6, 0);
        unbind_srv0(ctx);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_quad(
        &self,
        ctx: &ID3D11DeviceContext,
        rect: RectF,
        screen_size: [f32; 2],
        corner_radius: f32,
        alpha: f32,
        color_mul: [f32; 4],
        is_premultiplied: bool,
        srv: Option<&ID3D11ShaderResourceView>,
    ) -> Result<()> {
        if alpha <= 0.001 || rect.w <= 0.5 || rect.h <= 0.5 {
            return Ok(());
        }

        let params = QuadParams {
            rect_px: [rect.x, rect.y, rect.w, rect.h],
            screen_size,
            corner_radius,
            alpha,
            color_mul,
            is_premultiplied: if is_premultiplied { 1.0 } else { 0.0 },
            has_texture: if srv.is_some() { 1.0 } else { 0.0 },
            stroke_width: 0.0,
            dash_period: 0.0,
        };
        update_cbuffer(ctx, &self.cbuffer, &params)?;

        ctx.VSSetShader(&self.vs_textured_quad, None);
        ctx.PSSetShader(&self.ps_textured_quad, None);
        if let Some(s) = srv {
            let srvs = [Some(s.clone())];
            ctx.PSSetShaderResources(0, Some(&srvs));
        } else {
            unbind_srv0(ctx);
        }
        ctx.Draw(6, 0);
        unbind_srv0(ctx);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_dashed_rect(
        &self,
        ctx: &ID3D11DeviceContext,
        rect: RectF,
        screen_size: [f32; 2],
        corner_radius: f32,
        alpha: f32,
        color: [f32; 4],
        stroke_width: f32,
        dash_period: f32,
    ) -> Result<()> {
        if alpha <= 0.001 || rect.w <= 0.5 || rect.h <= 0.5 || stroke_width <= 0.0 {
            return Ok(());
        }

        let params = QuadParams {
            rect_px: [rect.x, rect.y, rect.w, rect.h],
            screen_size,
            corner_radius,
            alpha,
            color_mul: color,
            is_premultiplied: 0.0,
            has_texture: 0.0,
            stroke_width,
            dash_period,
        };
        update_cbuffer(ctx, &self.cbuffer, &params)?;

        ctx.VSSetShader(&self.vs_textured_quad, None);
        ctx.PSSetShader(&self.ps_textured_quad, None);
        unbind_srv0(ctx);
        ctx.Draw(6, 0);
        Ok(())
    }
}

unsafe fn set_viewport(ctx: &ID3D11DeviceContext, width: u32, height: u32) {
    set_viewport_min_depth(ctx, width, height, 0.0);
}

unsafe fn set_viewport_min_depth(
    ctx: &ID3D11DeviceContext,
    width: u32,
    height: u32,
    min_depth: f32,
) {
    let vp = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width.max(1) as f32,
        Height: height.max(1) as f32,
        MinDepth: min_depth.clamp(0.0, 0.9999),
        MaxDepth: 1.0,
    };
    ctx.RSSetViewports(Some(&[vp]));
}

unsafe fn unbind_srv0(ctx: &ID3D11DeviceContext) {
    let none_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
    ctx.PSSetShaderResources(0, Some(&none_srv));
}

unsafe fn update_cbuffer<T: Copy>(
    ctx: &ID3D11DeviceContext,
    cbuffer: &ID3D11Buffer,
    data: &T,
) -> Result<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    ctx.Map(cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
    std::ptr::copy_nonoverlapping(data as *const T as *const u8, mapped.pData as *mut u8, size_of::<T>());
    ctx.Unmap(cbuffer, 0);
    Ok(())
}

pub(crate) fn compile_shader(
    source: &str,
    source_name: &str,
    entry_point: &str,
    target: &str,
) -> Result<Vec<u8>> {
    let c_name = CString::new(source_name).unwrap_or_default();
    let c_entry = CString::new(entry_point).unwrap_or_default();
    let c_target = CString::new(target).unwrap_or_default();

    unsafe {
        let mut code_blob: Option<ID3DBlob> = None;
        let mut error_blob: Option<ID3DBlob> = None;
        let hr = D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            PCSTR(c_name.as_ptr() as *const u8),
            None,
            None,
            PCSTR(c_entry.as_ptr() as *const u8),
            PCSTR(c_target.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code_blob,
            Some(&mut error_blob),
        );

        if let Err(e) = hr {
            if let Some(err) = error_blob {
                let msg = std::slice::from_raw_parts(
                    err.GetBufferPointer() as *const u8,
                    err.GetBufferSize(),
                );
                eprintln!(
                    "HLSL compile error in {} ({} / {}): {}",
                    source_name,
                    entry_point,
                    target,
                    String::from_utf8_lossy(msg)
                );
            }
            return Err(e);
        }

        let blob = code_blob.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let bytes = std::slice::from_raw_parts(
            blob.GetBufferPointer() as *const u8,
            blob.GetBufferSize(),
        );
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_all_hlsl_shaders() {
        let targets = [
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "VSFullscreen", "vs_5_0"),
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSDownsample", "ps_5_0"),
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSGaussianH", "ps_5_0"),
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSGaussianV", "ps_5_0"),
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSBackdrop", "ps_5_0"),
            (BLUR_KAWASE_HLSL, "blur_kawase.hlsl", "PSBlit", "ps_5_0"),
            (CARD_SDF_HLSL, "card_sdf.hlsl", "VSCard", "vs_5_0"),
            (CARD_SDF_HLSL, "card_sdf.hlsl", "PSCard", "ps_5_0"),
            (CARD_SDF_HLSL, "card_sdf.hlsl", "VSCardInterior", "vs_5_0"),
            (CARD_SDF_HLSL, "card_sdf.hlsl", "PSCardInterior", "ps_5_0"),
            (HUD_GLASS_HLSL, "hud_glass.hlsl", "VSGlassPanel", "vs_5_0"),
            (HUD_GLASS_HLSL, "hud_glass.hlsl", "PSGlassPanel", "ps_5_0"),
            (HUD_GLASS_HLSL, "hud_glass.hlsl", "VSTexturedQuad", "vs_5_0"),
            (HUD_GLASS_HLSL, "hud_glass.hlsl", "PSTexturedQuad", "ps_5_0"),
        ];

        for (src, file, entry, profile) in targets {
            let bc = compile_shader(src, file, entry, profile)
                .unwrap_or_else(|e| panic!("Failed to compile {file}::{entry} ({profile}): {e}"));
            assert!(!bc.is_empty(), "Empty bytecode for {file}::{entry}");
        }
    }

    #[test]
    fn cbuffer_layouts_are_16_byte_aligned() {
        assert_eq!(size_of::<BlurParams>(), 32);
        assert_eq!(size_of::<CardParams>(), 64);
        assert_eq!(size_of::<GlassParams>(), 80);
        assert_eq!(size_of::<QuadParams>(), 64);
    }

    #[test]
    fn progressive_blur_plan_covers_all_bands() {
        // 0.0 -> pure sharp, no passes
        let p0 = compute_progressive_blur_plan(0.0, false);
        assert_eq!(p0.sigma_full, 0.0);
        assert_eq!(p0.glass_t, 0.0);
        assert_eq!(p0.level_a, BlurLevel::Sharp);
        assert_eq!(p0.level_b, BlurLevel::Sharp);
        assert_eq!(p0.blend, 0.0);
        assert!(p0.run_half.is_none() && p0.run_quarter.is_none() && p0.run_eighth.is_none());

        // 0.05 -> Sharp -> Half handoff (sigma_full ~ 0.404)
        let p05 = compute_progressive_blur_plan(0.05, false);
        assert_eq!(p05.level_a, BlurLevel::Sharp);
        assert_eq!(p05.level_b, BlurLevel::Half);
        assert!(p05.blend > 0.0 && p05.blend < 1.0);
        assert!(p05.run_half.is_some_and(|s| (s - 0.35).abs() < 1e-5));
        assert!(p05.run_quarter.is_none() && p05.run_eighth.is_none());

        // 0.15 -> pure Half (sigma_full ~ 2.22)
        let p15 = compute_progressive_blur_plan(0.15, false);
        assert_eq!(p15.level_a, BlurLevel::Half);
        assert_eq!(p15.level_b, BlurLevel::Half);
        assert_eq!(p15.blend, 0.0);
        assert!(p15.run_half.is_some());
        assert!(p15.run_quarter.is_none() && p15.run_eighth.is_none());

        // 0.30 -> Half -> Quarter matched-sigma handoff (sigma_full ~ 6.50)
        let p30 = compute_progressive_blur_plan(0.30, false);
        assert_eq!(p30.level_a, BlurLevel::Half);
        assert_eq!(p30.level_b, BlurLevel::Quarter);
        assert!(p30.blend > 0.0 && p30.blend < 1.0);
        let sh = p30.run_half.expect("half pass required in Half->Quarter handoff");
        let sq = p30.run_quarter.expect("quarter pass required in Half->Quarter handoff");
        assert!((sh * 2.0 - p30.sigma_full).abs() < 1e-4);
        assert!((sq * 4.0 - p30.sigma_full).abs() < 1e-4);
        assert!(p30.run_eighth.is_none());

        // 0.45 -> pure Quarter (sigma_full ~ 12.18)
        let p45 = compute_progressive_blur_plan(0.45, false);
        assert_eq!(p45.level_a, BlurLevel::Quarter);
        assert_eq!(p45.level_b, BlurLevel::Quarter);
        assert_eq!(p45.blend, 0.0);
        assert!(p45.run_half.is_none());
        assert!(p45.run_quarter.is_some());
        assert!(p45.run_eighth.is_none());

        // 0.55 -> Quarter -> Eighth matched-sigma handoff (sigma_full ~ 16.63)
        let p55 = compute_progressive_blur_plan(0.55, false);
        assert_eq!(p55.level_a, BlurLevel::Quarter);
        assert_eq!(p55.level_b, BlurLevel::Eighth);
        assert!(p55.blend > 0.0 && p55.blend < 1.0);
        assert!(p55.run_half.is_none());
        let sq2 = p55.run_quarter.expect("quarter pass required in Quarter->Eighth handoff");
        let se2 = p55.run_eighth.expect("eighth pass required in Quarter->Eighth handoff");
        assert!((sq2 * 4.0 - p55.sigma_full).abs() < 1e-4);
        assert!((se2 * 8.0 - p55.sigma_full).abs() < 1e-4);

        // 0.60, 0.85, 1.0 -> pure Eighth with continuously growing sigma up to 42.0
        let p60 = compute_progressive_blur_plan(0.60, false);
        let p85 = compute_progressive_blur_plan(0.85, false);
        let p100 = compute_progressive_blur_plan(1.0, false);
        for p in [p60, p85, p100] {
            assert_eq!(p.level_a, BlurLevel::Eighth);
            assert_eq!(p.level_b, BlurLevel::Eighth);
            assert_eq!(p.blend, 0.0);
            assert!(p.run_half.is_none() && p.run_quarter.is_none());
            assert!(p.run_eighth.is_some());
        }
        assert!((p100.sigma_full - 42.0).abs() < 1e-4);
        assert!((p100.glass_t - 1.0).abs() < 1e-5);
        assert!((p100.run_eighth.unwrap() - 5.25).abs() < 1e-4);
    }

    #[test]
    fn progressive_blur_sigma_is_strictly_monotonic_and_unclamped_through_one() {
        let mut prev_sigma = -1.0_f32;
        let mut prev_glass = -1.0_f32;
        for step in 0..=100 {
            let t = step as f32 / 100.0;
            let plan = compute_progressive_blur_plan(t, false);
            assert!(
                plan.sigma_full > prev_sigma,
                "sigma_full not strictly increasing at t={t}: {} <= {prev_sigma}",
                plan.sigma_full
            );
            assert!(
                plan.glass_t > prev_glass,
                "glass_t not strictly increasing at t={t}: {} <= {prev_glass}",
                plan.glass_t
            );
            assert!(plan.blend >= 0.0 && plan.blend <= 1.0);
            prev_sigma = plan.sigma_full;
            prev_glass = plan.glass_t;
        }
    }

    #[test]
    fn progressive_blur_force_deep_populates_eighth() {
        let low = compute_progressive_blur_plan(0.0, true);
        assert_eq!(low.level_a, BlurLevel::Eighth);
        assert_eq!(low.level_b, BlurLevel::Eighth);
        assert_eq!(low.blend, 0.0);
        assert!((low.glass_t - 0.85).abs() < 1e-5);
        assert!(low.run_half.is_none() && low.run_quarter.is_none());
        let expected_low_sigma = 42.0 * 0.85_f32.powf(1.55);
        assert!((low.sigma_full - expected_low_sigma).abs() < 1e-4);
        assert!((low.run_eighth.unwrap() - (expected_low_sigma / 8.0).max(2.0)).abs() < 1e-4);

        let high = compute_progressive_blur_plan(1.0, true);
        assert_eq!(high.level_a, BlurLevel::Eighth);
        assert_eq!(high.level_b, BlurLevel::Eighth);
        assert!((high.glass_t - 1.0).abs() < 1e-5);
        assert!((high.run_eighth.unwrap() - 5.25).abs() < 1e-4);
    }

    fn make_test_card(
        hwnd: isize,
        rect: RectF,
        z_index: i32,
        alpha: f32,
        corner_radius: f32,
        shadow_strength: f32,
    ) -> WindowCardPose {
        WindowCardPose {
            group_index: 0,
            window_index: 0,
            hwnd: crate::types::HwndKey(hwnd),
            app_id: crate::types::AppId::new("exe:test.exe"),
            app_name: "Test".to_string(),
            title: "Test".to_string(),
            rect,
            alpha,
            corner_radius,
            shadow_strength,
            shadow_scale: 1.0,
            elevation: 0.0,
            highlight: 0.0,
            dim: 0.0,
            z_index,
            show_title_pill: false,
            center_label: false,
            title_alpha: 0.0,
        }
    }

    #[test]
    fn half_res_transient_only_activates_during_mission_control_motion() {
        let mut scene = RenderScene {
            mode: OverlayMode::MissionControl,
            overlay_opacity: 1.0,
            backdrop_alpha: 1.0,
            blur_strength: 0.0,
            is_animating: true,
            allow_half_res_motion: true,
            should_be_visible: true,
            ..Default::default()
        };
        // Frame 0 (sharp desktop handoff) must stay native resolution.
        assert!(!should_use_half_res_transient(&scene, 2560, 1528));

        // Motion frame past Frame 0 enables half-res transient render target.
        scene.blur_strength = 0.25;
        assert!(should_use_half_res_transient(&scene, 2560, 1528));

        // Hover highlights / title fades / dwell timers in settled Mission Control set
        // is_animating=true with allow_half_res_motion=false -> MUST stay crisp native res!
        scene.allow_half_res_motion = false;
        assert!(!should_use_half_res_transient(&scene, 2560, 1528));
        scene.allow_half_res_motion = true;

        // Exit handoff dissolve (overlay_opacity < 1.0) must snap back to native resolution
        // immediately even if blur_strength is still slightly above 0.005.
        scene.blur_strength = 0.034;
        scene.overlay_opacity = 0.85;
        assert!(!should_use_half_res_transient(&scene, 2560, 1528));
        scene.overlay_opacity = 1.0;

        // Settled Mission Control must snap back to crisp native resolution.
        scene.is_animating = false;
        assert!(!should_use_half_res_transient(&scene, 2560, 1528));

        // Alt+Tab always stays native resolution.
        scene.is_animating = true;
        scene.mode = OverlayMode::AltTab { locked: false };
        assert!(!should_use_half_res_transient(&scene, 2560, 1528));
    }

    #[test]
    fn quantize_text_width_buckets_to_16px_with_floor() {
        assert_eq!(quantize_text_width(10.0), 24.0);
        assert_eq!(quantize_text_width(31.9), 24.0);
        assert_eq!(quantize_text_width(32.0), 32.0);
        assert_eq!(quantize_text_width(399.5), 384.0);
        assert_eq!(quantize_text_width(400.0), 400.0);
    }

    #[test]
    fn occlusion_culling_skips_fully_covered_cards_and_keeps_peeking_or_alpha_cards() {
        let cards = vec![
            // Behind maximized top window -> should be culled
            make_test_card(1, RectF::new(200.0, 200.0, 800.0, 600.0), 10, 1.0, 8.0, 0.0),
            // Behind maximized top window with shadow -> still completely inside viewport -> culled
            make_test_card(2, RectF::new(100.0, 100.0, 900.0, 700.0), 20, 1.0, 8.0, 0.8),
            // Maximized sharp opaque foreground window covering full viewport
            make_test_card(3, RectF::new(0.0, 0.0, 2560.0, 1528.0), 100, 1.0, 0.0, 0.0),
        ];
        let order = vec![0, 1, 2];
        let mut occ = Vec::new();
        let mut vis = Vec::new();
        cull_occluded_cards(&cards, &order, 1.5, 2560, 1528, |_| false, &mut occ, &mut vis);
        assert_eq!(vis, vec![2]);

        // If top card has an alpha mask (custom silhouette), lower cards must NOT be culled.
        cull_occluded_cards(
            &cards,
            &order,
            1.5,
            2560,
            1528,
            |c| c.hwnd.0 == 3,
            &mut occ,
            &mut vis,
        );
        assert_eq!(vis, vec![0, 1, 2]);

        // If top card is smaller and rounded, a peeking lower card is preserved in back-to-front order.
        let cards_partial = vec![
            make_test_card(1, RectF::new(100.0, 100.0, 1200.0, 800.0), 10, 1.0, 8.0, 0.5),
            make_test_card(2, RectF::new(300.0, 200.0, 600.0, 400.0), 50, 1.0, 12.0, 0.5),
        ];
        cull_occluded_cards(
            &cards_partial,
            &[0, 1],
            1.5,
            2560,
            1528,
            |_| false,
            &mut occ,
            &mut vis,
        );
        assert_eq!(vis, vec![0, 1]);
    }
}
