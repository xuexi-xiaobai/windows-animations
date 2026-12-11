// Spring scale effect for the WinFlow DirectComposition overlay.
//
// A single textured quad drawn as a triangle strip. Both minimize/restore and the
// subtle close animation share this shader; `screen.z` selects the variant.
//
// Constant buffer layout MUST stay in sync with `FrameConstants` in
// src/render/pipeline.rs.

cbuffer FrameConstants : register(b0)
{
    float4 src_rect; // left, top, right, bottom  (monitor-local px)
    float4 target;   // anchor_x, anchor_y, slot_width, suck_amount
    float4 screen;   // width, height, mode, alpha
    float4 extra;    // eased (fullness 0..1, may overshoot on spring restore), reserved x3
};

Texture2D    g_tex  : register(t0);
SamplerState g_samp : register(s0);

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

static const float2 kQuadUV[4] =
{
    float2(0.0, 0.0),
    float2(1.0, 0.0),
    float2(0.0, 1.0),
    float2(1.0, 1.0),
};

float EdgeCoverage(float2 uv)
{
    float2 fw = max(fwidth(uv), float2(1e-5, 1e-5));
    float2 d  = min(uv, 1.0 - uv);
    float  e  = saturate(min(d.x / fw.x, d.y / fw.y));
    return smoothstep(0.0, 1.0, e);
}

VSOut VSMain(uint vid : SV_VertexID)
{
    float2 uv          = kQuadUV[vid];
    float2 src_size    = float2(src_rect.z - src_rect.x, src_rect.w - src_rect.y);
    float2 src_center  = (src_rect.xy + src_rect.zw) * 0.5;
    float  mode        = screen.z;

    // `e` is the fullness of the window: 0 = tucked / small, 1 = full size.
    // Spring curves may overshoot slightly above 1.0 for a juicy restore bounce.
    float e = extra.x;
    float scale;
    float2 center;

    if (mode < 0.5)
    {
        // Minimize / Restore: grow from a small stamp at the taskbar anchor and
        // glide towards the original window center.
        scale  = lerp(0.10, 1.0, e);
        center = lerp(target.xy, src_center, e);
    }
    else
    {
        // Close: shrink slightly in place around the window center and drift down.
        scale  = lerp(1.0, 0.90, e);
        center = src_center + float2(0.0, 18.0 * e);
    }

    // Negative scale would mirror the quad; clamp defensively on spring undershoot.
    scale = max(scale, 0.0);

    float2 px = center + (uv - 0.5) * src_size * scale;

    VSOut output;
    output.pos = float4(
        (px.x / screen.x) * 2.0 - 1.0,
        1.0 - (px.y / screen.y) * 2.0,
        0.0,
        1.0);
    output.uv = uv;
    return output;
}

float4 PSMain(VSOut input) : SV_Target
{
    float3 rgb = g_tex.Sample(g_samp, input.uv).rgb;

    // Desktop Duplication surfaces are opaque BGRA whose alpha byte is unreliable,
    // so alpha comes from the animation parameter rather than the texture.
    float a = saturate(screen.w) * EdgeCoverage(input.uv);

    // Premultiplied output to match the overlay blend state.
    return float4(rgb * a, a);
}
