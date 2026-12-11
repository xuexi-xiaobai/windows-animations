cbuffer GlassParams : register(b0) {
    float4 rect_px;
    float2 screen_size;
    float  corner_radius;
    float  alpha;
    float4 tint_rgba;
    float4 border_rgba;
    float  shadow_strength;
    float  blur_strength;
    float  has_backdrop;
    float  _pad0;
};

cbuffer QuadParams : register(b0) {
    float4 q_rect_px;
    float2 q_screen_size;
    float  q_corner_radius;
    float  q_alpha;
    float4 q_color_mul;
    float  q_is_premultiplied;
    float  q_has_texture;
    float  q_stroke_width;
    float  q_dash_period;
};

Texture2D<float4> main_tex : register(t0);
SamplerState linear_clamp  : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 px  : TEXCOORD0;
    float2 uv  : TEXCOORD1;
};

static const float2 kCorners[6] = {
    float2(0.0, 0.0),
    float2(1.0, 0.0),
    float2(0.0, 1.0),
    float2(1.0, 0.0),
    float2(1.0, 1.0),
    float2(0.0, 1.0)
};

float sdRoundedBox(float2 p, float2 half_size, float r) {
    r = min(r, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

VSOut VSGlassPanel(uint id : SV_VertexID) {
    VSOut o;
    float margin = 36.0;
    float2 c = kCorners[id];
    float2 exp_min = rect_px.xy - margin;
    float2 exp_size = rect_px.zw + margin * 2.0;
    float2 px = exp_min + c * exp_size;

    float2 ndc;
    ndc.x = (px.x / max(screen_size.x, 1.0)) * 2.0 - 1.0;
    ndc.y = 1.0 - (px.y / max(screen_size.y, 1.0)) * 2.0;

    o.pos = float4(ndc, 0.0, 1.0);
    o.px = px;
    o.uv = (px - rect_px.xy) / max(rect_px.zw, float2(1.0, 1.0));
    return o;
}

VSOut VSTexturedQuad(uint id : SV_VertexID) {
    VSOut o;
    float margin = (q_corner_radius > 0.0 || q_has_texture <= 0.5 || q_stroke_width > 0.0) ? 2.0 : 0.0;
    float2 c = kCorners[id];
    float2 exp_min = q_rect_px.xy - margin;
    float2 exp_size = q_rect_px.zw + margin * 2.0;
    float2 px = exp_min + c * exp_size;

    float2 ndc;
    ndc.x = (px.x / max(q_screen_size.x, 1.0)) * 2.0 - 1.0;
    ndc.y = 1.0 - (px.y / max(q_screen_size.y, 1.0)) * 2.0;

    o.pos = float4(ndc, 0.0, 1.0);
    o.px = px;
    o.uv = (px - q_rect_px.xy) / max(q_rect_px.zw, float2(1.0, 1.0));
    return o;
}

float4 PSGlassPanel(VSOut i) : SV_Target {
    float2 half_size = rect_px.zw * 0.5;
    float2 center = rect_px.xy + half_size;
    float2 p = i.px - center;

    float d = sdRoundedBox(p, half_size, corner_radius);
    float panel_mask = 1.0 - smoothstep(-0.6, 0.6, d);

    // Soft outer shadow
    float d_shadow = sdRoundedBox(p - float2(0.0, 6.0), half_size, corner_radius);
    float t1 = max(d_shadow + 1.0, 0.0) / 10.0;
    float t2 = max(d_shadow + 2.0, 0.0) / 18.0;
    float shadow_a = saturate(shadow_strength) * (0.40 * exp(-t1 * t1) + 0.22 * exp(-t2 * t2));

    float3 backdrop_rgb = float3(0.11, 0.12, 0.15);
    if (has_backdrop > 0.5) {
        float2 screen_uv = saturate(i.px / max(screen_size, float2(1.0, 1.0)));
        float3 sampled = main_tex.Sample(linear_clamp, screen_uv).rgb;
        float luma = dot(sampled, float3(0.2126, 0.7152, 0.0722));
        sampled = saturate(lerp(float3(luma, luma, luma), sampled, 1.70));
        backdrop_rgb = lerp(backdrop_rgb, sampled, saturate(blur_strength * 0.85 + 0.15));
    }

    // Translucent frosted glass tint + subtle top specular gradient
    float3 glass_rgb = lerp(backdrop_rgb, tint_rgba.rgb, saturate(tint_rgba.a));
    glass_rgb += (1.0 - saturate(i.uv.y)) * 0.035;

    // Crisp 1px specular border inside edge
    float border_mask = smoothstep(-1.6, -0.6, d) * (1.0 - smoothstep(-0.2, 0.6, d));
    glass_rgb = lerp(glass_rgb, border_rgba.rgb, saturate(border_rgba.a) * border_mask);

    float3 out_rgb = float3(0.0, 0.0, 0.0);
    float out_a = shadow_a;
    out_rgb = glass_rgb * panel_mask + out_rgb * (1.0 - panel_mask);
    out_a = panel_mask + out_a * (1.0 - panel_mask);

    float a = saturate(alpha);
    return float4(out_rgb * a, out_a * a);
}

float4 PSTexturedQuad(VSOut i) : SV_Target {
    float mask = 1.0;
    if (q_stroke_width > 0.0 && q_has_texture <= 0.5) {
        float2 half_size = q_rect_px.zw * 0.5;
        float2 center = q_rect_px.xy + half_size;
        float2 p = i.px - center;
        float r = min(max(q_corner_radius, 0.0), min(half_size.x, half_size.y));
        float d = sdRoundedBox(p, half_size, r);
        float half_sw = q_stroke_width * 0.5;
        float stroke_mask = 1.0 - smoothstep(half_sw - 0.6, half_sw + 0.6, abs(d + half_sw));

        if (q_dash_period > 0.5) {
            float r_mid = max(r - half_sw, 0.0);
            float hx = max(half_size.x - r, 0.0);
            float hy = max(half_size.y - r, 0.0);
            float half_pi = 1.5707963268;
            float arc = half_pi * r_mid;
            float P = 4.0 * hx + 4.0 * hy + 4.0 * arc;

            if (P > 0.01) {
                float s = 0.0;
                if (p.x > hx && p.y < -hy) {
                    float ang = atan2(p.x - hx, -(p.y + hy));
                    s = 2.0 * hx + (r_mid * ang);
                } else if (p.x > hx && p.y > hy) {
                    float ang = atan2(p.y - hy, p.x - hx);
                    s = 2.0 * hx + arc + 2.0 * hy + (r_mid * ang);
                } else if (p.x < -hx && p.y > hy) {
                    float ang = atan2(-(p.x + hx), p.y - hy);
                    s = 4.0 * hx + 2.0 * arc + 2.0 * hy + (r_mid * ang);
                } else if (p.x < -hx && p.y < -hy) {
                    float ang = atan2(-(p.y + hy), -(p.x + hx));
                    s = 4.0 * hx + 3.0 * arc + 4.0 * hy + (r_mid * ang);
                } else if (p.y <= 0.0 && abs(p.x) <= hx) {
                    s = p.x + hx;
                } else if (p.x > 0.0 && abs(p.y) <= hy) {
                    s = 2.0 * hx + arc + (p.y + hy);
                } else if (p.y > 0.0 && abs(p.x) <= hx) {
                    s = 2.0 * hx + 2.0 * arc + 2.0 * hy + (hx - p.x);
                } else {
                    s = 4.0 * hx + 3.0 * arc + 2.0 * hy + (hy - p.y);
                }

                float num_dashes = max(round(P / max(q_dash_period, 4.0)), 8.0);
                float period = P / num_dashes;
                float phase = fmod(max(s, 0.0), period);
                float dist_center = abs(phase - period * 0.5);
                float half_dash = period * 0.28; // 56% dash, 44% gap, centered in cell => zero wraparound seam
                float dash_mask = 1.0 - smoothstep(half_dash - 0.65, half_dash + 0.65, dist_center);
                mask = stroke_mask * dash_mask;
            } else {
                mask = stroke_mask;
            }
        } else {
            mask = stroke_mask;
        }
    } else if (q_corner_radius > 0.0 || q_has_texture <= 0.5) {
        float2 half_size = q_rect_px.zw * 0.5;
        float2 center = q_rect_px.xy + half_size;
        float2 p = i.px - center;
        float d = sdRoundedBox(p, half_size, q_corner_radius);
        mask = 1.0 - smoothstep(-0.5, 0.5, d);
    }

    float3 rgb;
    float a;
    if (q_has_texture > 0.5) {
        float4 tex = main_tex.Sample(linear_clamp, saturate(i.uv));
        if (q_is_premultiplied > 0.5) {
            // DirectWrite surface: already premultiplied BGRA8
            rgb = tex.rgb * q_color_mul.rgb * q_color_mul.a;
            a = tex.a * q_color_mul.a;
        } else {
            // App icon (BgraBitmap): straight-alpha BGRA8 -> premultiply
            a = tex.a * q_color_mul.a;
            rgb = tex.rgb * q_color_mul.rgb * a;
        }
    } else {
        a = q_color_mul.a;
        rgb = q_color_mul.rgb * a;
    }

    float total_mul = saturate(q_alpha) * mask;
    return float4(rgb * total_mul, a * total_mul);
}
