use windows::core::{s, Result};
use windows::Win32::Graphics::Direct3D::{
    Fxc::D3DCompile, ID3DInclude, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};

// The live fixture runs on the 2560x1600 display with a 64px taskbar.
// Preserve all eight full-width scanlines and sample every 8x8 cell of the work area.
pub const GRID_W: usize = 320;
pub const GRID_H: usize = 192;
pub const PACK_W: u32 = 2560;
pub const PACK_H: u32 = 8 + (GRID_W * GRID_H) as u32 / PACK_W;
const SRC: &str = r#"
Texture2D<float4> desktop : register(t0);
static const uint lineY[8] = {260,460,720,1020,1300,1495,24,1532};
float4 vs_main(uint vid : SV_VertexID) : SV_Position {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
uint ps_main(float4 pos : SV_Position) : SV_Target {
    uint2 p = (uint2)pos.xy;
    uint2 src;
    if (p.y < 8) src = uint2(p.x, lineY[p.y]);
    else src = uint2((p.x % 320) * 8 + 4, ((p.y - 8) * 8 + p.x / 320) * 8 + 4);
    uint3 rgb = (uint3)round(desktop.Load(int3(src, 0)).rgb * 255.0);
    return (rgb.r << 16) | (rgb.g << 8) | rgb.b;
}
"#;

/// Packs 8 full-width scanlines + 320x192 work-area grid into an `R32_UINT` texture array
/// using the 3D render pipeline (`vs_5_0`/`ps_5_0` -> RTV) instead of GPGPU compute,
/// avoiding Intel UHD 3D<->Compute pipeline drain stalls during concurrent DWM/WinFlow frames.
pub struct GridPack {
    pub ring: ID3D11Texture2D,
    pub staging: ID3D11Texture2D,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    views: Vec<Option<ID3D11RenderTargetView>>,
}

impl GridPack {
    pub unsafe fn new(device: &ID3D11Device, count: u32) -> Result<Self> {
        let mut vs_blob = None;
        D3DCompile(
            SRC.as_ptr().cast(),
            SRC.len(),
            s!("grid"),
            None,
            None::<&ID3DInclude>,
            s!("vs_main"),
            s!("vs_5_0"),
            0,
            0,
            &mut vs_blob,
            None,
        )?;
        let vs_blob = vs_blob.unwrap();
        let mut vs = None;
        device.CreateVertexShader(
            std::slice::from_raw_parts(vs_blob.GetBufferPointer().cast(), vs_blob.GetBufferSize()),
            None::<&ID3D11ClassLinkage>,
            Some(&mut vs),
        )?;

        let mut ps_blob = None;
        D3DCompile(
            SRC.as_ptr().cast(),
            SRC.len(),
            s!("grid"),
            None,
            None::<&ID3DInclude>,
            s!("ps_main"),
            s!("ps_5_0"),
            0,
            0,
            &mut ps_blob,
            None,
        )?;
        let ps_blob = ps_blob.unwrap();
        let mut ps = None;
        device.CreatePixelShader(
            std::slice::from_raw_parts(ps_blob.GetBufferPointer().cast(), ps_blob.GetBufferSize()),
            None::<&ID3D11ClassLinkage>,
            Some(&mut ps),
        )?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: PACK_W,
            Height: PACK_H,
            MipLevels: 1,
            ArraySize: count,
            Format: DXGI_FORMAT_R32_UINT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut ring = None;
        device.CreateTexture2D(&desc, None, Some(&mut ring))?;
        let ring = ring.unwrap();
        let mut staging = None;
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ArraySize: 1,
                ..desc
            },
            None,
            Some(&mut staging),
        )?;
        let mut views = Vec::with_capacity(count as usize);
        for i in 0..count {
            let vd = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: desc.Format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_RTV {
                        MipSlice: 0,
                        FirstArraySlice: i,
                        ArraySize: 1,
                    },
                },
            };
            let mut view = None;
            device.CreateRenderTargetView(&ring, Some(&vd), Some(&mut view))?;
            views.push(view);
        }
        Ok(Self {
            ring,
            staging: staging.unwrap(),
            vs: vs.unwrap(),
            ps: ps.unwrap(),
            views,
        })
    }

    pub unsafe fn record(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        slot: usize,
    ) -> Result<()> {
        let mut srv = None;
        device.CreateShaderResourceView(src, None, Some(&mut srv))?;
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: PACK_W as f32,
            Height: PACK_H as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&self.vs, None);
        ctx.PSSetShader(&self.ps, None);
        ctx.PSSetShaderResources(0, Some(&[srv]));
        ctx.RSSetViewports(Some(&[vp]));
        ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
        ctx.OMSetRenderTargets(
            Some(&[self.views[slot].clone()]),
            None::<&ID3D11DepthStencilView>,
        );
        ctx.Draw(3, 0);
        ctx.PSSetShaderResources(0, Some(&[None]));
        ctx.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
        Ok(())
    }
}
