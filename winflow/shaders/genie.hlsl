// Genie funnel effect for the WinFlow DirectComposition overlay.
//
// The mesh is a 32 x 48 tessellation of the captured window quad. UV (0,0) is the
// top-left of the captured texture and (1,1) the bottom-right. Everything below is
// expressed in monitor-local physical pixels so the vertex shader can place the
// deformed quad directly in the overlay's NDC space.
//
// Constant buffer layout MUST stay in sync with `FrameConstants` in
// src/render/pipeline.rs (four 16-byte aligned float4 rows).

cbuffer FrameConstants : register(b0)
{
    float4 src_rect; // left, top, right, bottom  (monitor-local px)
    float4 target;   // anchor_x, anchor_y, slot_width, suck_amount
    float4 screen;   // width, height, mode, alpha
    float4 extra;    // eased (unused by genie), reserved x3
};

Texture2D    g_tex  : register(t0);
SamplerState g_samp : register(s0);

struct VSIn
{
    float2 uv : TEXCOORD0;
};

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

// Anti-aliased coverage for the four texture borders. The quad is heavily warped
// near the neck, so a screen-space derivative based ramp keeps the silhouette
// from looking stair-stepped at any pinch amount.
float EdgeCoverage(float2 uv)
{
    float2 fw = max(fwidth(uv), float2(1e-5, 1e-5));
    float2 d  = min(uv, 1.0 - uv);
    float  e  = saturate(min(d.x / fw.x, d.y / fw.y));
    return smoothstep(0.0, 1.0, e);
}

float EaseOutQuad(float x)
{
    x = saturate(x);
    float inv = 1.0 - x;
    return 1.0 - inv * inv;
}

float EaseInOutSine(float x)
{
    x = saturate(x);
    return 0.5 - 0.5 * cos(3.14159265 * x);
}

VSOut VSMain(VSIn input)
{
    const float PI = 3.14159265;

    float src_left   = src_rect.x;
    float src_top    = src_rect.y;
    float src_right  = src_rect.z;
    float src_bottom = src_rect.w;

    float target_x   = target.x;
    float target_y   = target.y;
    float slot_w     = target.z;

    // Linear progress in [0, 1]: 0 = full window, 1 = fully tucked into taskbar.
    // Single-stage easing here ensures smooth visible motion from Frame 0 onward
    // (no double-easing frozen dead-zone at startup).
    float suck = saturate(target.w);

    // Phase 1 (0.00 -> 0.50): immediate ease-out bend into funnel neck while
    // bottom edge glides smoothly down to kiss the taskbar icon slot.
    // Phase 2 (0.12 -> 1.00): top edge flows continuously down through the funnel
    // across the full duration for a relaxed, fluid macOS Genie feel.
    float pinch = EaseOutQuad(suck / 0.50);
    float bot_t = EaseOutQuad(suck / 0.50);
    float top_t = EaseInOutSine((suck - 0.12) / 0.88);

    float top_y = lerp(src_top, target_y, top_t);
    float bot_y = lerp(src_bottom, target_y, bot_t);
    float py    = lerp(top_y, bot_y, input.uv.y);

    // Normalized vertical travel, drives the S-curve that bends the sides
    // smoothly into the taskbar icon slot width.
    float t_y   = saturate((py - src_top) / max(1.0, target_y - src_top));
    float curve = 0.5 - 0.5 * cos(PI * t_y);

    float left_edge  = lerp(src_left,  target_x - slot_w * 0.5, curve * pinch);
    float right_edge = lerp(src_right, target_x + slot_w * 0.5, curve * pinch);
    float px         = lerp(left_edge, right_edge, input.uv.x);

    VSOut output;
    output.pos = float4(
        (px / screen.x) * 2.0 - 1.0,
        1.0 - (py / screen.y) * 2.0,
        0.0,
        1.0);
    output.uv = input.uv;
    return output;
}

float4 PSMain(VSOut input) : SV_Target
{
    float3 rgb = g_tex.Sample(g_samp, input.uv).rgb;

    // Desktop Duplication surfaces are opaque BGRA whose alpha byte is unreliable,
    // so alpha is rebuilt from the animation parameter instead of the texture.
    float a = saturate(screen.w) * EdgeCoverage(input.uv);

    // Premultiplied output: the blend state expects (rgb * a, a) everywhere.
    return float4(rgb * a, a);
}
