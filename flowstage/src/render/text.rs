//! [Hydrogen-5] Direct2D / DirectWrite high-DPI Chinese text rasterizer & GPU texture cache.
#![allow(dead_code)]

use crate::gpu::GpuContext;
use crate::types::GpuTexture;
use std::collections::HashMap;
use windows::core::{w, Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;

const MAX_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TextCacheKey {
    text: String,
    font_size_tenths: i32,
    max_width_px: u32,
    bold: bool,
    color_rgba_u8: [u8; 4],
}

pub struct TextRenderer {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    cache: HashMap<TextCacheKey, GpuTexture>,
}

impl TextRenderer {
    pub fn new(_gpu: &GpuContext) -> Result<Self> {
        unsafe {
            let d2d_factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Self {
                d2d_factory,
                dwrite_factory,
                cache: HashMap::with_capacity(64),
            })
        }
    }

    pub fn render_label(
        &mut self,
        gpu: &GpuContext,
        text: &str,
        font_size_px: f32,
        max_width_px: f32,
        bold: bool,
        color_rgba: [f32; 4],
    ) -> Option<GpuTexture> {
        if text.is_empty() || font_size_px <= 1.0 || max_width_px <= 1.0 {
            return None;
        }

        let key = TextCacheKey {
            text: text.to_string(),
            font_size_tenths: (font_size_px * 10.0).round() as i32,
            max_width_px: max_width_px.ceil().max(1.0) as u32,
            bold,
            color_rgba_u8: [
                float_to_u8(color_rgba[0]),
                float_to_u8(color_rgba[1]),
                float_to_u8(color_rgba[2]),
                float_to_u8(color_rgba[3]),
            ],
        };

        if let Some(cached) = self.cache.get(&key) {
            return Some(cached.clone());
        }

        let tex = self
            .rasterize_label(gpu, text, font_size_px, max_width_px, bold, color_rgba)
            .ok()?;

        if self.cache.len() >= MAX_CACHE_ENTRIES {
            self.cache.clear();
        }
        self.cache.insert(key, tex.clone());
        Some(tex)
    }

    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    fn rasterize_label(
        &self,
        gpu: &GpuContext,
        text: &str,
        font_size_px: f32,
        max_width_px: f32,
        bold: bool,
        color_rgba: [f32; 4],
    ) -> Result<GpuTexture> {
        unsafe {
            let weight = if bold {
                DWRITE_FONT_WEIGHT_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            };

            let text_format = self.dwrite_factory.CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_px,
                w!("zh-CN"),
            )?;

            text_format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;

            let trimming_sign = self
                .dwrite_factory
                .CreateEllipsisTrimmingSign(&text_format)?;
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            text_format.SetTrimming(&trimming, &trimming_sign)?;

            let wide: Vec<u16> = text.encode_utf16().collect();
            let text_layout = self.dwrite_factory.CreateTextLayout(
                &wide,
                &text_format,
                max_width_px,
                font_size_px * 2.0,
            )?;

            let mut metrics = DWRITE_TEXT_METRICS::default();
            text_layout.GetMetrics(&mut metrics)?;

            let pad = 2.0f32;
            let tex_w = ((metrics.width.ceil() + pad * 2.0)
                .clamp(1.0, max_width_px.ceil() + pad * 2.0)) as u32;
            let tex_h = ((metrics.height.ceil() + pad * 2.0).max(1.0)) as u32;

            let desc = D3D11_TEXTURE2D_DESC {
                Width: tex_w,
                Height: tex_h,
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

            let mut texture: Option<ID3D11Texture2D> = None;
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();

            let surface: IDXGISurface = texture.cast()?;
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };

            let d2d_rt = self
                .d2d_factory
                .CreateDxgiSurfaceRenderTarget(&surface, &rt_props)?;
            d2d_rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let brush = d2d_rt.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: color_rgba[0],
                    g: color_rgba[1],
                    b: color_rgba[2],
                    a: color_rgba[3],
                },
                None,
            )?;

            d2d_rt.BeginDraw();
            d2d_rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            d2d_rt.DrawTextLayout(
                D2D_POINT_2F { x: pad, y: pad },
                &text_layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
            d2d_rt.EndDraw(None, None)?;

            let mut srv: Option<ID3D11ShaderResourceView> = None;
            gpu.device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            let srv = srv.unwrap();

            Ok(GpuTexture {
                texture,
                srv,
                width: tex_w,
                height: tex_h,
                has_alpha_mask: true,
            })
        }
    }
}

#[inline]
fn float_to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}
