//! GPU render pipeline for the overlay.
//!
//! Both effects compile their HLSL at startup (embedded with `include_str!`) and
//! share one premultiplied-alpha blend state, one linear clamp sampler and a pool
//! of 16-byte aligned dynamic constant buffers. `render_to_rtv` walks a
//! `RenderItem` list, uploads per-item constants into a pooled buffer slot and
//! issues one draw per item, so overlapping Genie animations each get their own
//! cbuffer without relying on driver-side `WRITE_DISCARD` aliasing semantics.
//!
//! Shader constant layout (see both .hlsl files):
//! ```text
//! float4 src_rect; // left, top, right, bottom (monitor-local px)
//! float4 target;   // anchor_x, anchor_y, slot_width, suck_amount
//! float4 screen;   // width, height, mode, alpha
//! float4 extra;    // eased/fullness, reserved x3
//! ```

use crate::types::{EffectStyle, RectPx, RenderItem, TransitionKind};
use std::ffi::{c_void, CString};
use std::mem::size_of;
use windows::core::{PCSTR, Result};
use windows::Win32::Foundation::{BOOL, E_FAIL};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCompile, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3,
};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, ID3DInclude, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, D3D11_COMPARISON_ALWAYS, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, ID3D11BlendState, ID3D11Buffer,
    ID3D11ClassLinkage, ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext,
    ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32G32_FLOAT};

/// Genie mesh resolution: 32 x 48 cells.
const GENIE_COLS: u32 = 32;
const GENIE_ROWS: u32 = 48;

/// Number of dynamic constant buffers cycled across per-item draws. More slots
/// than any realistic concurrent-animation count, so a frame never binds the same
/// dynamic buffer to two draws it may still be reading from.
const MAX_CBUFFER_SLOTS: usize = 16;

/// Must match the `cbuffer FrameConstants` layout in both HLSL files.
#[repr(C)]
#[derive(Clone, Copy)]
struct FrameConstants {
    src_rect: [f32; 4],
    target: [f32; 4],
    screen: [f32; 4],
    extra: [f32; 4],
}

impl FrameConstants {
    fn from_item(item: &RenderItem, screen_w: f32, screen_h: f32) -> Self {
        let alpha = item.alpha.clamp(0.0, 1.0);
        let rect = item.src_rect;
        let src_rect = [
            rect.left as f32,
            rect.top as f32,
            rect.right as f32,
            rect.bottom as f32,
        ];
        let anchor = [
            item.target_anchor.x as f32,
            item.target_anchor.y as f32,
            item.target_slot_width.max(1.0),
        ];

        let is_close = item.kind == TransitionKind::Close;
        let use_genie = item.style == EffectStyle::Genie && !is_close;

        if use_genie {
            // Pass linear `progress` to the genie shader so its single-stage
            // easing starts moving immediately at t=0 with zero frozen dead-zone.
            let suck = match item.kind {
                TransitionKind::Minimize => item.progress,
                _ => 1.0 - item.progress,
            };
            Self {
                src_rect,
                target: [anchor[0], anchor[1], anchor[2], suck.clamp(0.0, 1.0)],
                screen: [screen_w, screen_h, 0.0, alpha],
                extra: [item.eased, 0.0, 0.0, 0.0],
            }
        } else if is_close {
            // Close always uses the spring shader; slight shrink + downward drift.
            Self {
                src_rect,
                target: [anchor[0], anchor[1], anchor[2], 0.0],
                screen: [screen_w, screen_h, 1.0, alpha],
                extra: [item.eased.clamp(0.0, 1.0), 0.0, 0.0, 0.0],
            }
        } else {
            // Animator already emits `eased` as fullness (1.0 -> 0.0 for Minimize,
            // 0.0 -> 1.0+ for Restore with spring overshoot).
            let fullness = item.eased;
            Self {
                src_rect,
                target: [anchor[0], anchor[1], anchor[2], 0.0],
                screen: [screen_w, screen_h, 0.0, alpha],
                extra: [fullness.clamp(-0.1, 1.1), 0.0, 0.0, 0.0],
            }
        }
    }
}

/// Compiled shaders, geometry and shared pipeline state.
pub struct RenderPipeline {
    genie_vs: ID3D11VertexShader,
    genie_ps: ID3D11PixelShader,
    genie_layout: ID3D11InputLayout,
    genie_vb: ID3D11Buffer,
    genie_ib: ID3D11Buffer,
    genie_index_count: u32,

    spring_vs: ID3D11VertexShader,
    spring_ps: ID3D11PixelShader,

    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    constants_pool: Vec<ID3D11Buffer>,
}

impl RenderPipeline {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let genie_src = include_str!("../../shaders/genie.hlsl");
        let spring_src = include_str!("../../shaders/spring_scale.hlsl");

        let genie_vs_code = compile_shader(genie_src, "VSMain", "vs_5_0")?;
        let genie_ps_code = compile_shader(genie_src, "PSMain", "ps_5_0")?;
        let spring_vs_code = compile_shader(spring_src, "VSMain", "vs_5_0")?;
        let spring_ps_code = compile_shader(spring_src, "PSMain", "ps_5_0")?;

        unsafe {
            let genie_vs = create_vertex_shader(device, &genie_vs_code)?;
            let genie_ps = create_pixel_shader(device, &genie_ps_code)?;
            let spring_vs = create_vertex_shader(device, &spring_vs_code)?;
            let spring_ps = create_pixel_shader(device, &spring_ps_code)?;

            // Genie mesh: (cols + 1) x (rows + 1) vertices with uv spanning [0,1]^2.
            let mut verts: Vec<[f32; 2]> = Vec::with_capacity(((GENIE_COLS + 1) * (GENIE_ROWS + 1)) as usize);
            for row in 0..=GENIE_ROWS {
                for col in 0..=GENIE_COLS {
                    verts.push([
                        col as f32 / GENIE_COLS as f32,
                        row as f32 / GENIE_ROWS as f32,
                    ]);
                }
            }

            let mut indices: Vec<u16> = Vec::with_capacity((GENIE_COLS * GENIE_ROWS * 6) as usize);
            let stride = GENIE_COLS + 1;
            for row in 0..GENIE_ROWS {
                for col in 0..GENIE_COLS {
                    let tl = (row * stride + col) as u16;
                    let tr = tl + 1;
                    let bl = ((row + 1) * stride + col) as u16;
                    let br = bl + 1;
                    indices.extend_from_slice(&[tl, tr, bl, tr, br, bl]);
                }
            }

            let vert_bytes = std::slice::from_raw_parts(
                verts.as_ptr() as *const u8,
                verts.len() * size_of::<[f32; 2]>(),
            );
            let index_bytes = std::slice::from_raw_parts(
                indices.as_ptr() as *const u8,
                indices.len() * size_of::<u16>(),
            );

            let genie_vb = create_immutable_buffer(
                device,
                vert_bytes,
                D3D11_BIND_VERTEX_BUFFER.0 as u32,
            )?;
            let genie_ib = create_immutable_buffer(
                device,
                index_bytes,
                D3D11_BIND_INDEX_BUFFER.0 as u32,
            )?;

            // Input layout for the genie mesh: a single float2 TEXCOORD0.
            let semantic = PCSTR::from_raw(b"TEXCOORD\0".as_ptr());
            let elements = [D3D11_INPUT_ELEMENT_DESC {
                SemanticName: semantic,
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            }];
            let mut genie_layout: Option<ID3D11InputLayout> = None;
            device.CreateInputLayout(
                &elements,
                blob_bytes(&genie_vs_code),
                Some(&mut genie_layout),
            )?;

            // A small pool of identical dynamic constant buffers, one slot per
            // concurrent draw, instead of a single buffer rewritten in place.
            let constants_desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<FrameConstants>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut constants_pool: Vec<ID3D11Buffer> =
                Vec::with_capacity(MAX_CBUFFER_SLOTS);
            for _ in 0..MAX_CBUFFER_SLOTS {
                let mut cb: Option<ID3D11Buffer> = None;
                device.CreateBuffer(&constants_desc, None, Some(&mut cb))?;
                constants_pool.push(cb.ok_or_else(windows::core::Error::from_win32)?);
            }

            let sampler = create_sampler(device)?;
            let blend = create_blend(device)?;
            let raster = create_rasterizer(device)?;

            Ok(Self {
                genie_vs,
                genie_ps,
                genie_layout: genie_layout
                    .ok_or_else(windows::core::Error::from_win32)?,
                genie_vb,
                genie_ib,
                genie_index_count: indices.len() as u32,
                spring_vs,
                spring_ps,
                sampler,
                blend,
                raster,
                constants_pool,
            })
        }
    }

    /// Clear `rtv` and draw every active item, back to front.
    ///
    /// Used by the dual-visual overlay loop to render `hold_items` to
    /// `overlay.hold_rtv()` and `anim_items` to `overlay.anim_rtv()`.
    #[cfg(test)]
    pub fn render_to_rtv(
        &self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        items: &[RenderItem],
    ) {
        self.render_items_to_rtv_rect(ctx, rtv, width, height, width, height, items, None);
    }

    /// Clear `clear_rect` (or full RTV when `None`) and draw every active item, back to front.
    pub fn render_to_rtv_rect(
        &self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        items: &[RenderItem],
        clear_rect: Option<RectPx>,
    ) {
        self.render_items_to_rtv_rect(ctx, rtv, width, height, width, height, items, clear_rect);
    }

    /// Clear `clear_rect` (in RTV pixel coordinates) and draw `items` whose coordinates are in
    /// `[0..logical_width, 0..logical_height]` into a `[target_width, target_height]` RTV.
    #[allow(clippy::too_many_arguments)]
    pub fn render_to_rtv_rect_scaled(
        &self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        logical_width: u32,
        logical_height: u32,
        items: &[RenderItem],
        clear_rect: Option<RectPx>,
    ) {
        self.render_items_to_rtv_rect(
            ctx,
            rtv,
            target_width,
            target_height,
            logical_width,
            logical_height,
            items,
            clear_rect,
        );
    }

    /// Draw `items` into an arbitrary render target (clearing it first).
    ///
    /// Split out so tests and dual-visual rendering can target any RTV cleanly.
    #[cfg(test)]
    pub fn render_items_to_rtv(
        &self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        items: &[RenderItem],
    ) {
        self.render_items_to_rtv_rect(ctx, rtv, width, height, width, height, items, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_items_to_rtv_rect(
        &self,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        logical_width: u32,
        logical_height: u32,
        items: &[RenderItem],
        clear_rect: Option<RectPx>,
    ) {
        unsafe {
            ctx.OMSetRenderTargets(
                Some(&[Some(rtv.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            crate::render::overlay::clear_rtv_dirty_rect(
                ctx,
                rtv,
                target_width,
                target_height,
                clear_rect,
            );

            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target_width as f32,
                Height: target_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[viewport]));

            // Item 0 lands directly onto zeroed transparent black, so skipping
            // hardware blend eliminates RTV read-modify-write traffic without
            // changing any output pixel.
            ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
            ctx.RSSetState(&self.raster);

            let screen_w = logical_width as f32;
            let screen_h = logical_height as f32;

            for (idx, item) in items.iter().enumerate() {
                if idx == 1 {
                    ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
                }
                // Each item gets its own pool slot, so two overlapping animations
                // never share a dynamic cbuffer within one frame.
                let cb = &self.constants_pool[idx % self.constants_pool.len()];
                let constants = FrameConstants::from_item(item, screen_w, screen_h);
                self.upload_constants(ctx, cb, &constants);

                let bound = Some(cb.clone());
                ctx.VSSetConstantBuffers(0, Some(&[bound.clone()]));
                ctx.PSSetConstantBuffers(0, Some(&[bound]));

                ctx.PSSetShaderResources(0, Some(&[Some(item.srv.clone())]));
                ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

                let use_genie =
                    item.style == EffectStyle::Genie && item.kind != TransitionKind::Close;

                if use_genie {
                    ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

                    let vb: Option<ID3D11Buffer> = Some(self.genie_vb.clone());
                    let stride = size_of::<[f32; 2]>() as u32;
                    let offset = 0u32;
                    ctx.IASetVertexBuffers(0, 1, Some(&vb), Some(&stride), Some(&offset));
                    ctx.IASetIndexBuffer(&self.genie_ib, DXGI_FORMAT_R16_UINT, 0);
                    ctx.IASetInputLayout(&self.genie_layout);

                    ctx.VSSetShader(&self.genie_vs, None);
                    ctx.PSSetShader(&self.genie_ps, None);
                    ctx.DrawIndexed(self.genie_index_count, 0, 0);
                } else {
                    // SpringScale VS derives the quad from SV_VertexID: unbind the
                    // genie mesh so no stale IA state leaks between items.
                    ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                    ctx.IASetVertexBuffers(0, 0, None, None, None);
                    ctx.IASetIndexBuffer(None, DXGI_FORMAT_R16_UINT, 0);
                    ctx.IASetInputLayout(None::<&ID3D11InputLayout>);

                    ctx.VSSetShader(&self.spring_vs, None);
                    ctx.PSSetShader(&self.spring_ps, None);
                    ctx.Draw(4, 0);
                }
            }

            // Release the SRV binding so cached VRAM textures can be freed cleanly.
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
    }

    fn upload_constants(
        &self,
        ctx: &ID3D11DeviceContext,
        cb: &ID3D11Buffer,
        constants: &FrameConstants,
    ) {
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE {
                pData: std::ptr::null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            if ctx
                .Map(cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .is_ok()
            {
                std::ptr::copy_nonoverlapping(
                    constants as *const FrameConstants as *const u8,
                    mapped.pData as *mut u8,
                    size_of::<FrameConstants>(),
                );
                ctx.Unmap(cb, 0);
            }
        }
    }
}

unsafe fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
}

fn compile_shader(source: &str, entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry_c = CString::new(entry).map_err(|_| windows::core::Error::from(E_FAIL))?;
    let target_c = CString::new(target).map_err(|_| windows::core::Error::from(E_FAIL))?;

    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;

        let result = D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            PCSTR::from_raw(b"winflow\0".as_ptr()),
            None,
            None::<&ID3DInclude>,
            PCSTR::from_raw(entry_c.as_ptr() as *const u8),
            PCSTR::from_raw(target_c.as_ptr() as *const u8),
            D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        );

        if let Err(err) = result {
            if let Some(blob) = errors {
                let message = String::from_utf8_lossy(blob_bytes(&blob));
                eprintln!("winflow: shader {entry} ({target}) failed to compile:\n{message}");
            }
            return Err(err);
        }

        code.ok_or_else(|| windows::core::Error::from(E_FAIL))
    }
}

unsafe fn create_vertex_shader(device: &ID3D11Device, blob: &ID3DBlob) -> Result<ID3D11VertexShader> {
    let mut shader: Option<ID3D11VertexShader> = None;
    device.CreateVertexShader(blob_bytes(blob), None::<&ID3D11ClassLinkage>, Some(&mut shader))?;
    shader.ok_or_else(windows::core::Error::from_win32)
}

unsafe fn create_pixel_shader(device: &ID3D11Device, blob: &ID3DBlob) -> Result<ID3D11PixelShader> {
    let mut shader: Option<ID3D11PixelShader> = None;
    device.CreatePixelShader(blob_bytes(blob), None::<&ID3D11ClassLinkage>, Some(&mut shader))?;
    shader.ok_or_else(windows::core::Error::from_win32)
}

unsafe fn create_immutable_buffer(
    device: &ID3D11Device,
    bytes: &[u8],
    bind_flags: u32,
) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: bytes.len() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr() as *const c_void,
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };

    let mut buffer: Option<ID3D11Buffer> = None;
    device.CreateBuffer(&desc, Some(&init), Some(&mut buffer))?;
    buffer.ok_or_else(windows::core::Error::from_win32)
}

unsafe fn create_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };

    let mut sampler: Option<ID3D11SamplerState> = None;
    device.CreateSamplerState(&desc, Some(&mut sampler))?;
    sampler.ok_or_else(windows::core::Error::from_win32)
}

unsafe fn create_blend(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut targets = [D3D11_RENDER_TARGET_BLEND_DESC::default(); 8];
    targets[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: BOOL(1),
        // Premultiplied alpha: dst = src + dst * (1 - src.a)
        SrcBlend: D3D11_BLEND_ONE,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ONE,
        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: 0x0F,
    };

    let desc = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: BOOL(0),
        IndependentBlendEnable: BOOL(0),
        RenderTarget: targets,
    };

    let mut blend: Option<ID3D11BlendState> = None;
    device.CreateBlendState(&desc, Some(&mut blend))?;
    blend.ok_or_else(windows::core::Error::from_win32)
}

unsafe fn create_rasterizer(device: &ID3D11Device) -> Result<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: BOOL(0),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: BOOL(1),
        ScissorEnable: BOOL(0),
        MultisampleEnable: BOOL(0),
        AntialiasedLineEnable: BOOL(0),
    };

    let mut raster: Option<ID3D11RasterizerState> = None;
    device.CreateRasterizerState(&desc, Some(&mut raster))?;
    raster.ok_or_else(windows::core::Error::from_win32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PointPx, RectPx};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

    const RT_WIDTH: u32 = 320;
    const RT_HEIGHT: u32 = 200;

    fn create_warp_device() -> (ID3D11Device, ID3D11DeviceContext) {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let levels = [D3D_FEATURE_LEVEL_11_0];
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                None::<&HMODULE>,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("create WARP D3D11 device");
            (device.expect("device"), context.expect("context"))
        }
    }

    /// Solid BGRA texture + SRV, standing in for a captured window frame.
    fn solid_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bgra: [u8; 4],
    ) -> (ID3D11Texture2D, ID3D11ShaderResourceView) {
        let pixels = vec![bgra; (width * height) as usize];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const c_void,
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut texture))
                .expect("create solid texture");
            let texture = texture.expect("solid texture");
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))
                .expect("create solid srv");
            (texture, srv.expect("solid srv"))
        }
    }

    fn create_render_target(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> (ID3D11Texture2D, ID3D11RenderTargetView) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .expect("create render target");
            let texture = texture.expect("render target");
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device
                .CreateRenderTargetView(&texture, None, Some(&mut rtv))
                .expect("create rtv");
            (texture, rtv.expect("rtv"))
        }
    }

    fn count_red_blue_pixels(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> (usize, usize) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        unsafe {
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .expect("create staging texture");
            let staging = staging.expect("staging texture");

            ctx.CopyResource(&staging, target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map staging texture");

            let mut red = 0usize;
            let mut blue = 0usize;
            let base = mapped.pData as *const u8;
            for y in 0..height {
                let row = base.add((y * mapped.RowPitch) as usize);
                for x in 0..width {
                    let px = row.add((x * 4) as usize);
                    let b = *px;
                    let g = *px.add(1);
                    let r = *px.add(2);
                    if r > 180 && g < 80 && b < 80 {
                        red += 1;
                    }
                    if b > 180 && g < 80 && r < 80 {
                        blue += 1;
                    }
                }
            }

            ctx.Unmap(&staging, 0);
            (red, blue)
        }
    }

    fn genie_item(hwnd: isize, progress: f32, rect: RectPx, anchor: PointPx, srv: ID3D11ShaderResourceView) -> RenderItem {
        RenderItem {
            hwnd,
            kind: TransitionKind::Minimize,
            style: EffectStyle::Genie,
            progress,
            eased: progress,
            alpha: 1.0,
            src_rect: rect,
            target_anchor: anchor,
            target_slot_width: 40.0,
            srv,
        }
    }

    /// Pixel-level proof that two concurrent Genie minimizations are composited
    /// into a single frame: window A (red, mid-flight) and window B (blue, later
    /// stage) must both leave substantial colored pixels on the render target.
    #[test]
    fn renders_two_concurrent_genie_windows_in_one_frame() {
        let (device, ctx) = create_warp_device();
        let pipeline = RenderPipeline::new(&device).expect("create render pipeline");

        // BGRA byte order: red = (0, 0, 255, 255), blue = (255, 0, 0, 255).
        let (_tex_a, srv_a) = solid_texture(&device, 120, 120, [0, 0, 255, 255]);
        let (_tex_b, srv_b) = solid_texture(&device, 120, 120, [255, 0, 0, 255]);

        let items = [
            genie_item(
                1,
                0.35,
                RectPx::new(20, 20, 140, 140),
                PointPx { x: 80, y: 190 },
                srv_a,
            ),
            genie_item(
                2,
                0.65,
                RectPx::new(180, 20, 300, 140),
                PointPx { x: 240, y: 190 },
                srv_b,
            ),
        ];

        let (target, rtv) = create_render_target(&device, RT_WIDTH, RT_HEIGHT);
        pipeline.render_items_to_rtv(&ctx, &rtv, RT_WIDTH, RT_HEIGHT, &items);

        let (red, blue) = count_red_blue_pixels(&device, &ctx, &target, RT_WIDTH, RT_HEIGHT);
        assert!(
            red > 500,
            "window A (red) should cover a substantial area, found {red} red pixels"
        );
        assert!(
            blue > 300,
            "window B (blue) should cover a substantial area, found {blue} blue pixels"
        );
    }

    fn count_opaque_and_nonzero_pixels(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> (usize, usize) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        unsafe {
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .expect("create staging texture");
            let staging = staging.expect("staging texture");

            ctx.CopyResource(&staging, target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map staging texture");

            let mut opaque_red = 0usize;
            let mut non_transparent = 0usize;
            let base = mapped.pData as *const u8;
            for y in 0..height {
                let row = base.add((y * mapped.RowPitch) as usize);
                for x in 0..width {
                    let px = row.add((x * 4) as usize);
                    let b = *px;
                    let g = *px.add(1);
                    let r = *px.add(2);
                    let a = *px.add(3);
                    if b != 0 || g != 0 || r != 0 || a != 0 {
                        non_transparent += 1;
                    }
                    if a == 255 && r > 200 && g < 30 && b < 30 {
                        opaque_red += 1;
                    }
                }
            }

            ctx.Unmap(&staging, 0);
            (opaque_red, non_transparent)
        }
    }

    #[test]
    fn render_to_rtv_renders_spring_scale_hold_opaque_and_clears_when_empty() {
        let (device, ctx) = create_warp_device();
        let pipeline = RenderPipeline::new(&device).expect("create render pipeline");

        let (_tex, srv) = solid_texture(&device, 120, 100, [0, 0, 255, 255]);
        let hold_rect = RectPx::new(40, 30, 160, 130);
        let hold_item = RenderItem {
            hwnd: 0x9999,
            kind: TransitionKind::Restore,
            style: EffectStyle::SpringScale,
            progress: 1.0,
            eased: 1.0,
            alpha: 1.0,
            src_rect: hold_rect,
            target_anchor: hold_rect.center(),
            target_slot_width: 48.0,
            srv,
        };

        let (target, rtv) = create_render_target(&device, RT_WIDTH, RT_HEIGHT);
        pipeline.render_to_rtv(&ctx, &rtv, RT_WIDTH, RT_HEIGHT, &[hold_item]);

        let (opaque_red, non_transparent) =
            count_opaque_and_nonzero_pixels(&device, &ctx, &target, RT_WIDTH, RT_HEIGHT);
        assert!(
            opaque_red >= 10_000,
            "SpringScale hold (eased=1.0, progress=1.0) should render opaque red rect (~12000 px), got {opaque_red}"
        );
        assert!(non_transparent >= opaque_red);

        // Rendering an empty slice must clear the RTV cleanly back to [0, 0, 0, 0].
        pipeline.render_to_rtv(&ctx, &rtv, RT_WIDTH, RT_HEIGHT, &[]);
        let (opaque_after, non_transparent_after) =
            count_opaque_and_nonzero_pixels(&device, &ctx, &target, RT_WIDTH, RT_HEIGHT);
        assert_eq!(opaque_after, 0);
        assert_eq!(non_transparent_after, 0);
    }
}
