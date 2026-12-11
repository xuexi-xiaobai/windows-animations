//! [Hydrogen-5] Multi-pass D3D11 + HLSL render pipeline (Separable Gaussian frosted blur, SDF cards, glass HUD).
#![allow(dead_code)]

use crate::gpu::GpuContext;
use crate::render::text::TextRenderer;
use crate::types::{
    GlassPanelPose, GpuTexture, RectF, RenderScene, TextureProvider,
};
use std::ffi::{c_void, CString};
use std::mem::size_of;
use windows::core::{Interface, Result, PCSTR};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_ALWAYS, D3D11_CPU_ACCESS_WRITE,
    D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_WRITE_MASK_ZERO,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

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

#[derive(Clone, Copy, PartialEq, Eq)]
struct BlurCacheKey {
    source_ptr: usize,
    source_gen: u64,
    source_w: u32,
    source_h: u32,
    target_w: u32,
    target_h: u32,
    blur_q: u32,
    force_deep: bool,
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
        })
    }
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

    vs_card: ID3D11VertexShader,
    ps_card: ID3D11PixelShader,

    vs_glass_panel: ID3D11VertexShader,
    ps_glass_panel: ID3D11PixelShader,
    vs_textured_quad: ID3D11VertexShader,
    ps_textured_quad: ID3D11PixelShader,

    blend_premul: ID3D11BlendState,
    blend_opaque: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    depth_stencil: ID3D11DepthStencilState,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,

    blur_targets: Option<BlurTargets>,
    text: TextRenderer,
    card_order: Vec<usize>,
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

        let vs_card_bc = compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "VSCard", "vs_5_0")?;
        let ps_card_bc = compile_shader(CARD_SDF_HLSL, "card_sdf.hlsl", "PSCard", "ps_5_0")?;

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

            let mut vs_card = None;
            d.CreateVertexShader(&vs_card_bc, None, Some(&mut vs_card))?;
            let mut ps_card = None;
            d.CreatePixelShader(&ps_card_bc, None, Some(&mut ps_card))?;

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
                vs_card: vs_card.unwrap(),
                ps_card: ps_card.unwrap(),
                vs_glass_panel: vs_glass_panel.unwrap(),
                ps_glass_panel: ps_glass_panel.unwrap(),
                vs_textured_quad: vs_textured_quad.unwrap(),
                ps_textured_quad: ps_textured_quad.unwrap(),
                blend_premul: blend_premul.unwrap(),
                blend_opaque: blend_opaque.unwrap(),
                rasterizer: rasterizer.unwrap(),
                depth_stencil: depth_stencil.unwrap(),
                sampler: sampler.unwrap(),
                cbuffer: cbuffer.unwrap(),
                blur_targets: None,
                text,
                card_order: Vec::with_capacity(64),
            })
        }
    }

    /// Release intermediate blur render targets and cached text textures when idle.
    #[allow(dead_code)]
    pub fn trim_idle_resources(&mut self) {
        self.blur_targets = None;
        self.text.clear_cache();
    }

    pub fn render_scene(
        &mut self,
        gpu: &GpuContext,
        target_tex: &ID3D11Texture2D,
        scene: &RenderScene,
        textures: &dyn TextureProvider,
    ) -> Result<()> {
        unsafe {
            let mut tex_desc = Default::default();
            target_tex.GetDesc(&mut tex_desc);
            let target_w = tex_desc.Width.max(1);
            let target_h = tex_desc.Height.max(1);
            let screen_size = [target_w as f32, target_h as f32];

            let mut target_rtv: Option<ID3D11RenderTargetView> = None;
            gpu.device
                .CreateRenderTargetView(target_tex, None, Some(&mut target_rtv))?;
            let target_rtv = target_rtv.unwrap();

            let ctx = &gpu.context;

            // 1. Clear target back buffer to transparent
            ctx.ClearRenderTargetView(&target_rtv, &[0.0, 0.0, 0.0, 0.0]);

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

            // 2. Separable Gaussian frosted blur when backdrop or frosted glass panels are active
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
                        Some(bt) => bt.base_width != target_w || bt.base_height != target_h,
                        None => true,
                    };
                    if recreate {
                        self.blur_targets = Some(BlurTargets::new(&gpu.device, target_w, target_h)?);
                    }
                    if self.blur_targets.is_some() {
                        let backdrop_gen = textures.backdrop_generation();
                        let plan = self.run_gaussian_frosted_blur(
                            ctx,
                            backdrop_tex,
                            backdrop_gen,
                            scene.blur_strength,
                            force_deep,
                        )?;
                        blur_plan = Some(plan);
                    }
                }
            }
            let has_blurred = blur_plan.is_some();

            // Bind main back buffer with premultiplied alpha blending
            let rtvs = [Some(target_rtv.clone())];
            ctx.OMSetRenderTargets(Some(&rtvs), None);
            ctx.OMSetBlendState(&self.blend_premul, None, 0xFFFFFFFF);
            set_viewport(ctx, target_w, target_h);

            // 3. Mission Control blurred + dimmed backdrop
            if scene.backdrop_alpha > 0.001 {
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
                    ctx.Draw(3, 0);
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
            }

            // 4. Frosted glass panels (HUD pill + hover preview tray)
            if let Some(panel) = &scene.hud_panel {
                self.draw_glass_panel(ctx, panel, screen_size, has_blurred)?;
            }
            if let Some(panel) = &scene.preview_panel {
                self.draw_glass_panel(ctx, panel, screen_size, has_blurred)?;
            }

            // 5. Window cards sorted by ascending z_index
            self.card_order.clear();
            self.card_order.extend(0..scene.window_cards.len());
            self.card_order
                .sort_by_key(|&idx| scene.window_cards[idx].z_index);

            for i in 0..self.card_order.len() {
                let idx = self.card_order[i];
                let card = &scene.window_cards[idx];
                if card.alpha <= 0.001 || card.rect.w <= 0.5 || card.rect.h <= 0.5 {
                    continue;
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
                            let max_text_w = (card.rect.w - gpu.monitor.dp(36.0)).max(24.0);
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
                        let max_text_w = (card.rect.w - gpu.monitor.dp(28.0)).max(24.0);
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
    ) -> Result<ProgressiveBlurPlan> {
        let plan = compute_progressive_blur_plan(blur_strength, force_deep);
        let need_half_ds =
            plan.run_half.is_some() || plan.run_quarter.is_some() || plan.run_eighth.is_some();
        if !need_half_ds {
            return Ok(plan);
        }

        let effective_strength = if force_deep {
            blur_strength.max(0.85).clamp(0.0, 1.0)
        } else {
            blur_strength.clamp(0.0, 1.0)
        };
        let blur_q = (effective_strength * 512.0).round() as u32;
        let bt = self.blur_targets.as_ref().unwrap();
        let cache_key = BlurCacheKey {
            source_ptr: backdrop.texture.as_raw() as usize,
            source_gen: backdrop_gen,
            source_w: backdrop.width,
            source_h: backdrop.height,
            target_w: bt.base_width,
            target_h: bt.base_height,
            blur_q,
            force_deep,
        };
        if bt.cached_key == Some(cache_key) {
            return Ok(plan);
        }

        let need_quarter_ds = plan.run_quarter.is_some() || plan.run_eighth.is_some();
        let need_eighth_ds = plan.run_eighth.is_some();

        ctx.OMSetBlendState(&self.blend_opaque, None, 0xFFFFFFFF);
        ctx.VSSetShader(&self.vs_fullscreen, None);

        // Downsample pyramid first so coarser levels always read unblurred parents,
        // avoiding double-blurring during matched-sigma handoffs.
        self.blur_pass(
            ctx,
            &self.ps_downsample,
            &backdrop.srv,
            backdrop.width,
            backdrop.height,
            &bt.half_a,
            0.5,
        )?;

        if need_quarter_ds {
            self.blur_pass(
                ctx,
                &self.ps_downsample,
                &bt.half_a.srv,
                bt.half_a.width,
                bt.half_a.height,
                &bt.quarter,
                0.5,
            )?;
        }

        if need_eighth_ds {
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

        // Separable Gaussian passes on each active pyramid level
        if let Some(sigma_h) = plan.run_half {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.half_a.srv,
                bt.half_a.width,
                bt.half_a.height,
                &bt.half_b,
                sigma_h,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.half_b.srv,
                bt.half_b.width,
                bt.half_b.height,
                &bt.half_a,
                sigma_h,
            )?;
        }

        if let Some(sigma_q) = plan.run_quarter {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.quarter.srv,
                bt.quarter.width,
                bt.quarter.height,
                &bt.quarter_b,
                sigma_q,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.quarter_b.srv,
                bt.quarter_b.width,
                bt.quarter_b.height,
                &bt.quarter,
                sigma_q,
            )?;
        }

        if let Some(sigma_e) = plan.run_eighth {
            self.blur_pass(
                ctx,
                &self.ps_gaussian_h,
                &bt.eighth.srv,
                bt.eighth.width,
                bt.eighth.height,
                &bt.eighth_b,
                sigma_e,
            )?;
            self.blur_pass(
                ctx,
                &self.ps_gaussian_v,
                &bt.eighth_b.srv,
                bt.eighth_b.width,
                bt.eighth_b.height,
                &bt.eighth,
                sigma_e,
            )?;
        }

        unbind_srv0(ctx);
        ctx.OMSetRenderTargets(None, None);
        if let Some(bt) = self.blur_targets.as_mut() {
            bt.cached_key = Some(cache_key);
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
    let vp = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width.max(1) as f32,
        Height: height.max(1) as f32,
        MinDepth: 0.0,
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
            (CARD_SDF_HLSL, "card_sdf.hlsl", "VSCard", "vs_5_0"),
            (CARD_SDF_HLSL, "card_sdf.hlsl", "PSCard", "ps_5_0"),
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
}
