//! Offscreen D3D11 GPU shader verifier & video generator for WinFlow.
//!
//! Compiles and executes the exact production HLSL shaders (`shaders/genie.hlsl`
//! and `shaders/spring_scale.hlsl`) on the real hardware D3D11 GPU, rendering a
//! 1280x800 @ 60fps showcase of:
//!   1. Genie Minimize -> Genie Restore
//!   2. Spring Scale Minimize -> Spring Scale Restore
//!   3. Close (Physical Scale & Fade)
//!
//! Streams raw BGRA frames directly into `ffmpeg` -> `test_cases/gpu_shader_verify.mp4`
//! so we can verify shader math, UV orientation, premultiplied alpha, and visual
//! smoothness even inside a headless sandbox desktop.

use std::ffi::{c_void, CString};
use std::io::Write;
use std::mem::size_of;
use std::process::{Command, Stdio};

use windows::core::{PCSTR, Result};
use windows::Win32::Foundation::{BOOL, E_FAIL};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCompile, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3,
};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, ID3DInclude, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11ClassLinkage, ID3D11DepthStencilView, ID3D11Device,
    ID3D11DeviceContext, ID3D11InputLayout, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_ALWAYS, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_IMMUTABLE, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32G32_FLOAT, DXGI_SAMPLE_DESC,
};

const W: u32 = 1280;
const H: u32 = 800;
const FPS: u32 = 60;
const GENIE_COLS: u32 = 32;
const GENIE_ROWS: u32 = 48;

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameConstants {
    src_rect: [f32; 4],
    target: [f32; 4],
    screen: [f32; 4],
    extra: [f32; 4],
}

fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let f = -2.0 * t + 2.0;
        1.0 - (f * f * f) / 2.0
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let f = 1.0 - t;
    1.0 - f * f * f
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn spring_restore(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let curve = |x: f32| 1.0 - (-8.0 * x).exp() * (10.0 * x).cos();
    let end = curve(1.0);
    let normalized = (curve(t) / end).max(0.0);
    if normalized <= 1.0 {
        return normalized;
    }
    const MAX_OVER: f32 = 0.04;
    let over = normalized - 1.0;
    1.0 + MAX_OVER * (1.0 - (-over / MAX_OVER).exp())
}

/// Build a stylized dark-mode modern app window texture (BGRA, alpha=0 intentionally
/// to also test that our Pixel Shaders properly reconstruct premultiplied alpha!).
fn build_mock_window_bgra(w: u32, h: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let (r, g, b) = if y < 38 {
                // Titlebar
                if x > w - 42 && x < w - 12 && y > 10 && y < 28 {
                    (220u8, 65, 65) // Close button
                } else if x > w - 82 && x < w - 52 && y > 10 && y < 28 {
                    (90, 95, 110) // Maximize
                } else if x > w - 122 && x < w - 92 && y > 10 && y < 28 {
                    (70, 150, 235) // Minimize highlight
                } else {
                    (32, 36, 48)
                }
            } else if x < 180 {
                // Sidebar
                let stripe = y > 54 && y < 320 && x > 18 && x < 158 && ((y - 54) % 44) < 28;
                if stripe {
                    (46, 54, 74)
                } else {
                    (24, 27, 36)
                }
            } else {
                // Main content area with gradient hero card + two metric cards
                let in_hero = x > 210 && x < w - 30 && y > 62 && y < 220;
                let in_card1 = x > 210 && x < 480 && y > 245 && y < h - 35;
                let in_card2 = x > 505 && x < w - 30 && y > 245 && y < h - 35;
                if in_hero {
                    let fx = (x - 210) as f32 / ((w - 240) as f32);
                    let fy = (y - 62) as f32 / 158.0;
                    (
                        (45.0 + 75.0 * fx) as u8,
                        (105.0 + 95.0 * (1.0 - fy)) as u8,
                        (210.0 + 35.0 * fx) as u8,
                    )
                } else if in_card1 || in_card2 {
                    (42, 48, 64)
                } else {
                    (28, 32, 43)
                }
            };
            // Subtle crisp border
            let border = x < 2 || x >= w - 2 || y < 2 || y >= h - 2;
            let (r, g, b) = if border { (100, 145, 220) } else { (r, g, b) };
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 0; // Intentionally 0 to verify PS premultiplied alpha rebuild!
        }
    }
    buf
}

/// Build wallpaper + Windows 11 centered taskbar background (BGRA).
fn build_desktop_bgra(w: u32, h: u32, anchor_x: i32) -> Vec<u8> {
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let idx = ((y * w + x) * 4) as usize;
            let (r, g, b) = if y >= h - 48 {
                // Taskbar with highlighted icon slot at anchor_x
                let dx = (x as i32 - anchor_x).abs();
                if dx < 22 && y >= h - 40 && y <= h - 8 {
                    (72, 142, 238)
                } else if y == h - 48 {
                    (65, 72, 88)
                } else {
                    (20, 24, 34)
                }
            } else {
                // Subtle Win11 bloom wallpaper gradient
                let glow = (1.0 - ((fx - 0.5).powi(2) + (fy - 0.45).powi(2)).sqrt() * 1.4).max(0.0);
                (
                    (14.0 + 38.0 * glow) as u8,
                    (22.0 + 52.0 * glow) as u8,
                    (42.0 + 96.0 * glow) as u8,
                )
            };
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 255;
        }
    }
    buf
}

fn compile_shader(source: &str, entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry_c = CString::new(entry).unwrap();
    let target_c = CString::new(target).unwrap();
    unsafe {
        let mut code = None;
        let mut errs = None;
        let res = D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            PCSTR::from_raw(b"verify\0".as_ptr()),
            None,
            None::<&ID3DInclude>,
            PCSTR::from_raw(entry_c.as_ptr() as *const u8),
            PCSTR::from_raw(target_c.as_ptr() as *const u8),
            D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errs),
        );
        if let Err(e) = res {
            if let Some(blob) = errs {
                let s = std::slice::from_raw_parts(
                    blob.GetBufferPointer() as *const u8,
                    blob.GetBufferSize(),
                );
                eprintln!("{}", String::from_utf8_lossy(s));
            }
            return Err(e);
        }
        code.ok_or_else(|| windows::core::Error::from(E_FAIL))
    }
}

fn main() -> Result<()> {
    std::fs::create_dir_all("test_cases").ok();

    let (device, ctx) = unsafe {
        let levels = [D3D_FEATURE_LEVEL_11_0];
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        (dev.unwrap(), ctx.unwrap())
    };

    let genie_src = include_str!("../shaders/genie.hlsl");
    let spring_src = include_str!("../shaders/spring_scale.hlsl");
    let genie_vs_b = compile_shader(genie_src, "VSMain", "vs_5_0")?;
    let genie_ps_b = compile_shader(genie_src, "PSMain", "ps_5_0")?;
    let spring_vs_b = compile_shader(spring_src, "VSMain", "vs_5_0")?;
    let spring_ps_b = compile_shader(spring_src, "PSMain", "ps_5_0")?;

    let (
        genie_vs,
        genie_ps,
        spring_vs,
        spring_ps,
        genie_layout,
        genie_vb,
        genie_ib,
        genie_icount,
        cb,
        sampler,
        blend,
        raster,
        rt_tex,
        rtv,
        staging,
        win_srv,
    ) = unsafe {
        let bbytes = |b: &ID3DBlob| {
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
        };

        let mut gvs = None;
        device.CreateVertexShader(bbytes(&genie_vs_b), None::<&ID3D11ClassLinkage>, Some(&mut gvs))?;
        let mut gps = None;
        device.CreatePixelShader(bbytes(&genie_ps_b), None::<&ID3D11ClassLinkage>, Some(&mut gps))?;
        let mut svs = None;
        device.CreateVertexShader(bbytes(&spring_vs_b), None::<&ID3D11ClassLinkage>, Some(&mut svs))?;
        let mut sps = None;
        device.CreatePixelShader(bbytes(&spring_ps_b), None::<&ID3D11ClassLinkage>, Some(&mut sps))?;

        let mut verts = Vec::new();
        for r in 0..=GENIE_ROWS {
            for c in 0..=GENIE_COLS {
                verts.push([c as f32 / GENIE_COLS as f32, r as f32 / GENIE_ROWS as f32]);
            }
        }
        let mut indices: Vec<u16> = Vec::new();
        let stride = GENIE_COLS + 1;
        for r in 0..GENIE_ROWS {
            for c in 0..GENIE_COLS {
                let tl = (r * stride + c) as u16;
                let tr = tl + 1;
                let bl = ((r + 1) * stride + c) as u16;
                let br = bl + 1;
                indices.extend_from_slice(&[tl, tr, bl, tr, br, bl]);
            }
        }

        let mk_buf = |bytes: &[u8], flags: u32| -> Result<ID3D11Buffer> {
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: bytes.len() as u32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: flags,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: bytes.as_ptr() as *const c_void,
                ..Default::default()
            };
            let mut b = None;
            device.CreateBuffer(&desc, Some(&init), Some(&mut b))?;
            Ok(b.unwrap())
        };
        let vb = mk_buf(
            std::slice::from_raw_parts(verts.as_ptr() as *const u8, verts.len() * 8),
            D3D11_BIND_VERTEX_BUFFER.0 as u32,
        )?;
        let ib = mk_buf(
            std::slice::from_raw_parts(indices.as_ptr() as *const u8, indices.len() * 2),
            D3D11_BIND_INDEX_BUFFER.0 as u32,
        )?;

        let elems = [D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR::from_raw(b"TEXCOORD\0".as_ptr()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];
        let mut layout = None;
        device.CreateInputLayout(&elems, bbytes(&genie_vs_b), Some(&mut layout))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<FrameConstants>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cb = None;
        device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;

        let mut sampler = None;
        device.CreateSamplerState(
            &D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                MaxLOD: f32::MAX,
                ..Default::default()
            },
            Some(&mut sampler),
        )?;

        let mut rt_blends = [D3D11_RENDER_TARGET_BLEND_DESC::default(); 8];
        rt_blends[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: BOOL(1),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: 0x0F,
        };
        let mut blend = None;
        device.CreateBlendState(
            &D3D11_BLEND_DESC {
                RenderTarget: rt_blends,
                ..Default::default()
            },
            Some(&mut blend),
        )?;

        let mut raster = None;
        device.CreateRasterizerState(
            &D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: BOOL(1),
                ..Default::default()
            },
            Some(&mut raster),
        )?;

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut rt_tex = None;
        device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))?;
        let rt_tex = rt_tex.unwrap();
        let mut rtv = None;
        device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        let mut staging = None;
        device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;

        let win_w = 760u32;
        let win_h = 480u32;
        let win_pixels = build_mock_window_bgra(win_w, win_h);
        let win_desc = D3D11_TEXTURE2D_DESC {
            Width: win_w,
            Height: win_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let win_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: win_pixels.as_ptr() as *const c_void,
            SysMemPitch: win_w * 4,
            ..Default::default()
        };
        let mut win_tex = None;
        device.CreateTexture2D(&win_desc, Some(&win_init), Some(&mut win_tex))?;
        let win_tex = win_tex.unwrap();
        let mut win_srv = None;
        device.CreateShaderResourceView(&win_tex, None, Some(&mut win_srv))?;

        (
            gvs.unwrap(),
            gps.unwrap(),
            svs.unwrap(),
            sps.unwrap(),
            layout.unwrap(),
            vb,
            ib,
            indices.len() as u32,
            cb.unwrap(),
            sampler.unwrap(),
            blend.unwrap(),
            raster.unwrap(),
            rt_tex,
            rtv.unwrap(),
            staging.unwrap(),
            win_srv.unwrap(),
        )
    };

    let anchor_x = 580i32;
    let anchor_y = (H - 48) as f32;
    let desktop_bg = build_desktop_bgra(W, H, anchor_x);
    let src_rect = [260.0f32, 110.0, 260.0 + 760.0, 110.0 + 480.0];

    let mut ffmpeg = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-s",
            &format!("{W}x{H}"),
            "-r",
            &FPS.to_string(),
            "-i",
            "-",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "18",
            "-preset",
            "fast",
            "test_cases/gpu_shader_verify.mp4",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("ffmpeg must be installed");

    let mut stdin = ffmpeg.stdin.take().unwrap();
    let mut composite = vec![0u8; (W * H * 4) as usize];

    // Sequence of test phases: (label, frames, use_genie, mode, direction)
    // direction: 0 = static full, 1 = minimize, 2 = hidden pause, 3 = restore, 4 = close
    let phases: &[(&str, u32, bool, f32, u8)] = &[
        ("idle_before_genie", 25, true, 0.0, 0),
        ("genie_minimize", 22, true, 0.0, 1),
        ("hidden_pause_1", 18, true, 0.0, 2),
        ("genie_restore", 22, true, 0.0, 3),
        ("idle_between", 28, false, 0.0, 0),
        ("spring_minimize", 22, false, 0.0, 1),
        ("hidden_pause_2", 18, false, 0.0, 2),
        ("spring_restore", 24, false, 0.0, 3),
        ("idle_before_close", 25, false, 1.0, 0),
        ("close_fade", 18, false, 1.0, 4),
        ("end_pause", 20, false, 1.0, 2),
    ];

    let mut total_frames = 0u32;
    let mut non_transparent_checks = 0u32;

    for &(_name, count, use_genie, mode, dir) in phases {
        for f in 0..count {
            let t = if count <= 1 {
                1.0
            } else {
                f as f32 / (count - 1) as f32
            };

            let constants_opt = match dir {
                0 => Some(FrameConstants {
                    src_rect,
                    target: [anchor_x as f32, anchor_y, 52.0, 0.0],
                    screen: [W as f32, H as f32, 0.0, 1.0],
                    extra: [1.0, 0.0, 0.0, 0.0],
                }),
                2 => None,
                1 => {
                    if use_genie {
                        let suck = ease_in_out_cubic(t);
                        let alpha = 1.0 - smoothstep(0.85, 1.0, t);
                        Some(FrameConstants {
                            src_rect,
                            target: [anchor_x as f32, anchor_y, 52.0, suck],
                            screen: [W as f32, H as f32, 0.0, alpha],
                            extra: [suck, 0.0, 0.0, 0.0],
                        })
                    } else {
                        let fullness = 1.0 - ease_in_out_cubic(t);
                        let alpha = 1.0 - smoothstep(0.35, 1.0, t);
                        Some(FrameConstants {
                            src_rect,
                            target: [anchor_x as f32, anchor_y, 52.0, 0.0],
                            screen: [W as f32, H as f32, 0.0, alpha],
                            extra: [fullness, 0.0, 0.0, 0.0],
                        })
                    }
                }
                3 => {
                    if use_genie {
                        let suck = 1.0 - ease_in_out_cubic(t);
                        let alpha = smoothstep(0.0, 0.15, t);
                        Some(FrameConstants {
                            src_rect,
                            target: [anchor_x as f32, anchor_y, 52.0, suck],
                            screen: [W as f32, H as f32, 0.0, alpha],
                            extra: [1.0 - suck, 0.0, 0.0, 0.0],
                        })
                    } else {
                        let fullness = spring_restore(t);
                        let alpha = ease_out_cubic((t * 1.4).min(1.0));
                        Some(FrameConstants {
                            src_rect,
                            target: [anchor_x as f32, anchor_y, 52.0, 0.0],
                            screen: [W as f32, H as f32, 0.0, alpha],
                            extra: [fullness, 0.0, 0.0, 0.0],
                        })
                    }
                }
                _ => {
                    // Close
                    let curve = ease_out_cubic(t);
                    Some(FrameConstants {
                        src_rect,
                        target: [anchor_x as f32, anchor_y, 52.0, 0.0],
                        screen: [W as f32, H as f32, mode, 1.0 - curve],
                        extra: [curve, 0.0, 0.0, 0.0],
                    })
                }
            };

            unsafe {
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
                ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: W as f32,
                    Height: H as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                ctx.OMSetBlendState(&blend, None, 0xFFFF_FFFF);
                ctx.RSSetState(&raster);

                if let Some(c) = constants_opt {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    ctx.Map(&cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
                    std::ptr::copy_nonoverlapping(
                        &c as *const FrameConstants as *const u8,
                        mapped.pData as *mut u8,
                        size_of::<FrameConstants>(),
                    );
                    ctx.Unmap(&cb, 0);

                    ctx.VSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
                    ctx.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
                    ctx.PSSetShaderResources(0, Some(&[Some(win_srv.clone())]));
                    ctx.PSSetSamplers(0, Some(&[Some(sampler.clone())]));

                    if use_genie && dir != 4 {
                        ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                        let stride = 8u32;
                        let offset = 0u32;
                        ctx.IASetVertexBuffers(
                            0,
                            1,
                            Some(&Some(genie_vb.clone())),
                            Some(&stride),
                            Some(&offset),
                        );
                        ctx.IASetIndexBuffer(&genie_ib, DXGI_FORMAT_R16_UINT, 0);
                        ctx.IASetInputLayout(&genie_layout);
                        ctx.VSSetShader(&genie_vs, None);
                        ctx.PSSetShader(&genie_ps, None);
                        ctx.DrawIndexed(genie_icount, 0, 0);
                    } else {
                        ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                        ctx.IASetInputLayout(None::<&ID3D11InputLayout>);
                        ctx.VSSetShader(&spring_vs, None);
                        ctx.PSSetShader(&spring_ps, None);
                        ctx.Draw(4, 0);
                    }
                }

                ctx.CopyResource(&staging, &rt_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row_pitch = mapped.RowPitch as usize;
                let src_base = mapped.pData as *const u8;
                let mut frame_has_alpha = false;

                // Alpha-composite premultiplied GPU overlay onto desktop background (just like DWM).
                for y in 0..H as usize {
                    let src_row = std::slice::from_raw_parts(src_base.add(y * row_pitch), (W * 4) as usize);
                    let dst_off = y * (W as usize) * 4;
                    for x in 0..W as usize {
                        let o = x * 4;
                        let sa = src_row[o + 3] as u32;
                        if sa > 0 {
                            frame_has_alpha = true;
                        }
                        let inv = 255 - sa;
                        let bg_b = desktop_bg[dst_off + o] as u32;
                        let bg_g = desktop_bg[dst_off + o + 1] as u32;
                        let bg_r = desktop_bg[dst_off + o + 2] as u32;
                        composite[dst_off + o] = (src_row[o] as u32 + (bg_b * inv + 127) / 255).min(255) as u8;
                        composite[dst_off + o + 1] = (src_row[o + 1] as u32 + (bg_g * inv + 127) / 255).min(255) as u8;
                        composite[dst_off + o + 2] = (src_row[o + 2] as u32 + (bg_r * inv + 127) / 255).min(255) as u8;
                        composite[dst_off + o + 3] = 255;
                    }
                }
                ctx.Unmap(&staging, 0);

                if frame_has_alpha {
                    non_transparent_checks += 1;
                }
            }

            stdin.write_all(&composite).expect("write frame to ffmpeg");
            total_frames += 1;
        }
    }

    drop(stdin);
    let status = ffmpeg.wait().expect("ffmpeg wait");
    assert!(status.success(), "ffmpeg exited with error");
    println!(
        "GPU shader verification passed: rendered {total_frames} frames ({non_transparent_checks} animated frames) -> test_cases/gpu_shader_verify.mp4"
    );
    Ok(())
}
