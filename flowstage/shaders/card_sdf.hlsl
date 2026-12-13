cbuffer CardParams : register(b0) {
    float4 rect_px;
    float2 screen_size;
    float  corner_radius;
    float  alpha;
    float  shadow_strength;
    float  elevation;
    float  highlight;
    float  dim;
    float  has_texture;
    float  use_tex_alpha;
    float  shadow_scale;
    float  dpi_scale;
};

Texture2D<float4> card_tex : register(t0);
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

float gaussianCdfCompl(float d, float sigma) {
    float x = d / max(sigma, 1.0);
    float t = clamp(x * (1.5976 + 0.070566 * x * x), -20.0, 20.0);
    return 1.0 / (1.0 + exp(t));
}

float sampleSil(float2 px, float2 rect_pos, float2 rect_size, float2 half_size, float r) {
    float2 uv = (px - rect_pos) / max(rect_size, float2(1.0, 1.0));
    float d_local = sdRoundedBox(px - (rect_pos + half_size), half_size, r);
    float box_mask = 1.0 - smoothstep(-0.6, 0.6, d_local);
    return box_mask * saturate(card_tex.SampleLevel(linear_clamp, saturate(uv), 0.0).a);
}

float4 sampleCardCrisp(float2 uv, float2 dx, float2 dy, out float2 tex_dims) {
    float tw, th, levels;
    card_tex.GetDimensions(0, tw, th, levels);
    tex_dims = float2(tw, th);
    float2 half_tex = float2(0.5 / max(tw, 1.0), 0.5 / max(th, 1.0));
    float2 uv_min = half_tex;
    float2 uv_max = float2(1.0, 1.0) - half_tex;
    if (levels > 1.5) {
        return card_tex.SampleGrad(linear_clamp, clamp(uv, uv_min, uv_max), dx, dy);
    }
    float footprint = max(length(dx * tex_dims), length(dy * tex_dims));
    if (footprint > 1.25) {
        // 4-tap rotated/subpixel supersampling eliminates text shimmer & blur on downscaled cards
        float4 s0 = card_tex.SampleGrad(linear_clamp, clamp(uv + (-0.25 * dx - 0.25 * dy), uv_min, uv_max), dx, dy);
        float4 s1 = card_tex.SampleGrad(linear_clamp, clamp(uv + ( 0.25 * dx - 0.25 * dy), uv_min, uv_max), dx, dy);
        float4 s2 = card_tex.SampleGrad(linear_clamp, clamp(uv + (-0.25 * dx + 0.25 * dy), uv_min, uv_max), dx, dy);
        float4 s3 = card_tex.SampleGrad(linear_clamp, clamp(uv + ( 0.25 * dx + 0.25 * dy), uv_min, uv_max), dx, dy);
        return (s0 + s1 + s2 + s3) * 0.25;
    }
    return card_tex.SampleGrad(linear_clamp, clamp(uv, uv_min, uv_max), dx, dy);
}

float3 sampleCardOpaqueSanitized(float2 uv, float2 dx, float2 dy) {
    float2 tex_dims;
    float3 c = sampleCardCrisp(uv, dx, dy, tex_dims).rgb;
    float tw = tex_dims.x;
    float th = tex_dims.y;
    float2 px_coord = saturate(uv) * tex_dims;
    float dist_x = min(px_coord.x, tw - px_coord.x);
    float dist_y = min(px_coord.y, th - px_coord.y);
    float edge_dist = min(dist_x, dist_y);
    if (edge_dist < 2.75 && tw > 16.0 && th > 16.0) {
        float2 inset_uv = float2(
            clamp(uv.x, 3.5 / tw, 1.0 - 3.5 / tw),
            clamp(uv.y, 3.5 / th, 1.0 - 3.5 / th)
        );
        float3 c_in = card_tex.SampleGrad(linear_clamp, inset_uv, dx, dy).rgb;
        float luma_c = dot(c, float3(0.2126, 0.7152, 0.0722));
        float luma_in = dot(c_in, float3(0.2126, 0.7152, 0.0722));
        float drop = luma_in - luma_c;
        float is_dark_line = smoothstep(0.05, 0.15, drop);
        float edge_weight = 1.0 - smoothstep(1.5, 2.75, edge_dist);
        c = lerp(c, c_in, is_dark_line * edge_weight);
    }
    return c;
}

VSOut VSCard(uint id : SV_VertexID) {
    VSOut o;
    float elev = max(elevation, 0.0);
    float hl = max(highlight, 0.0);
    float sc = (shadow_scale > 0.01) ? clamp(shadow_scale, 0.25, 1.0) : 1.0;
    float dpi = (dpi_scale > 0.25) ? dpi_scale : 1.0;
    float px_scale = sc * dpi;
    float margin;
    if (shadow_strength <= 0.001 && hl <= 0.005) {
        margin = 2.0;
    } else if (shadow_strength <= 0.001) {
        margin = 16.0 * dpi + hl * 14.0;
    } else {
        margin = max((64.0 + elev * 14.0) * px_scale, 32.0) + hl * 14.0;
    }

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

float4 PSCard(VSOut i) : SV_Target {
    float2 half_size = rect_px.zw * 0.5;
    float2 center = rect_px.xy + half_size;
    float2 p = i.px - center;
    float elev = max(elevation, 0.0);
    float r = max(corner_radius, 0.0);

    float d = sdRoundedBox(p, half_size, r);
    float card_mask = 1.0 - smoothstep(-0.6, 0.6, d);
    // Compute UV derivatives in uniform control flow so SampleGrad inside `card_mask > 0.001`
    // selects deterministic mip levels on edge quads and lets FXC truly skip outer-margin fetches.
    float2 uv_dx = ddx(i.uv);
    float2 uv_dy = ddy(i.uv);

    float sc = (shadow_scale > 0.01) ? clamp(shadow_scale, 0.25, 1.0) : 1.0;
    float dpi = (dpi_scale > 0.25) ? dpi_scale : 1.0;
    float px_scale = sc * dpi;

    float shadow_alpha = 0.0;
    float key_y = 0.0;
    float d_key = 0.0;
    bool compute_shadow = shadow_strength > 0.001 && (card_mask < 0.999 || (has_texture > 0.5 && use_tex_alpha > 0.5));
    if (compute_shadow) {
        // Calibrated Windows 11 DWM ThemeShadow (active desktop: y=12dp, sigma=17dp, inset=3dp;
        // ambient: y=2dp, sigma=5dp), smoothly scaling with live window size (sc) & elevation (elev).
        key_y = (12.0 + elev * 2.0) * px_scale;
        float key_sigma = (17.0 + elev * 3.0) * px_scale;
        float key_inset = 3.0 * px_scale;
        float2 key_half = max(half_size - key_inset, float2(1.0, 1.0));
        float key_r = max(r - key_inset * 0.5, 0.0);
        d_key = sdRoundedBox(p - float2(0.0, key_y), key_half, key_r);
        float key_a = gaussianCdfCompl(d_key, key_sigma);

        float amb_y = 2.0 * px_scale;
        float amb_sigma = (5.0 + elev * 1.0) * px_scale;
        float d_amb = sdRoundedBox(p - float2(0.0, amb_y), half_size, r);
        float amb_a = gaussianCdfCompl(d_amb, amb_sigma);

        shadow_alpha = saturate(shadow_strength) * (0.28 * key_a + 0.14 * amb_a);
    }

    float hl = saturate(highlight);
    float a = saturate(alpha);

    if (has_texture > 0.5 && use_tex_alpha > 0.5) {
        float2 size_safe = max(rect_px.zw, float2(1.0, 1.0));
        float4 tex = float4(0.0, 0.0, 0.0, 0.0);
        if (card_mask > 0.001) {
            float2 tex_dims;
            tex = sampleCardCrisp(i.uv, uv_dx, uv_dy, tex_dims);
        }
        float tex_a = saturate(tex.a);
        float3 straight_rgb = (tex_a > 0.004) ? saturate(tex.rgb / tex_a) : float3(0.0, 0.0, 0.0);
        float sil_mask = card_mask * tex_a;
        float3 card_rgb = lerp(straight_rgb, straight_rgb * 0.65, saturate(dim));

        // Silhouette-aware soft drop shadow matching irregular/custom contours
        float sil_shadow = 0.0;
        if (shadow_strength > 0.001) {
            float2 sh_uv = (i.px - float2(0.0, key_y) - rect_px.xy) / size_safe;
            float2 sh_step = ((3.5 + elev * 2.5) * px_scale) / size_safe;
            float sh_a0 = card_tex.Sample(linear_clamp, saturate(sh_uv)).a;
            float sh_a1 = card_tex.Sample(linear_clamp, saturate(sh_uv + float2( sh_step.x,  sh_step.y))).a;
            float sh_a2 = card_tex.Sample(linear_clamp, saturate(sh_uv + float2(-sh_step.x,  sh_step.y))).a;
            float sh_a3 = card_tex.Sample(linear_clamp, saturate(sh_uv + float2( sh_step.x, -sh_step.y))).a;
            float sh_a4 = card_tex.Sample(linear_clamp, saturate(sh_uv + float2(-sh_step.x, -sh_step.y))).a;
            float sh_sil = saturate(sh_a0 * 0.36 + (sh_a1 + sh_a2 + sh_a3 + sh_a4) * 0.16);
            float sh_gate = (d_key <= 2.0) ? sh_sil : (sh_sil * saturate(1.0 - (d_key - 2.0) / max((18.0 + elev * 8.0) * px_scale, 4.0)));
            sil_shadow = shadow_alpha * sh_gate;
        }

        float3 out_rgb = float3(0.0, 0.0, 0.0);
        float out_a = sil_shadow;
        float3 sel_blue = float3(0.18, 0.50, 0.99);

        if (hl > 0.005) {
            float h0 = sampleSil(i.px + float2( 6.0,  0.0), rect_px.xy, size_safe, half_size, r);
            float h1 = sampleSil(i.px + float2(-6.0,  0.0), rect_px.xy, size_safe, half_size, r);
            float h2 = sampleSil(i.px + float2( 0.0,  6.0), rect_px.xy, size_safe, half_size, r);
            float h3 = sampleSil(i.px + float2( 0.0, -6.0), rect_px.xy, size_safe, half_size, r);
            float h4 = sampleSil(i.px + float2( 4.2,  4.2), rect_px.xy, size_safe, half_size, r);
            float h5 = sampleSil(i.px + float2(-4.2,  4.2), rect_px.xy, size_safe, half_size, r);
            float h6 = sampleSil(i.px + float2( 4.2, -4.2), rect_px.xy, size_safe, half_size, r);
            float h7 = sampleSil(i.px + float2(-4.2, -4.2), rect_px.xy, size_safe, half_size, r);
            float halo_sil = saturate((h0 + h1 + h2 + h3 + h4 + h5 + h6 + h7) * 0.125);
            float glow_a = hl * 0.36 * halo_sil * (1.0 - sil_mask);
            out_rgb = sel_blue * glow_a + out_rgb * (1.0 - glow_a);
            out_a = glow_a + out_a * (1.0 - glow_a);
        }

        out_rgb = card_rgb * sil_mask + out_rgb * (1.0 - sil_mask);
        out_a = sil_mask + out_a * (1.0 - sil_mask);

        if (hl > 0.005) {
            static const float2 dirs[8] = {
                float2( 1.0,     0.0),
                float2(-1.0,     0.0),
                float2( 0.0,     1.0),
                float2( 0.0,    -1.0),
                float2( 0.7071,  0.7071),
                float2(-0.7071,  0.7071),
                float2( 0.7071, -0.7071),
                float2(-0.7071, -0.7071)
            };
            float dilate = sil_mask;
            float erode = sil_mask;
            [unroll]
            for (int k = 0; k < 8; ++k) {
                float s_out = sampleSil(i.px + dirs[k] * 3.0, rect_px.xy, size_safe, half_size, r);
                float s_in  = sampleSil(i.px + dirs[k] * 0.8, rect_px.xy, size_safe, half_size, r);
                dilate = max(dilate, s_out);
                erode  = min(erode, s_in);
            }
            float sil_ring = saturate(dilate - erode) * hl;
            out_rgb = sel_blue * sil_ring + out_rgb * (1.0 - sil_ring);
            out_a = sil_ring + out_a * (1.0 - sil_ring);
        }

        return float4(out_rgb * a, out_a * a);
    }

    // Card interior (force window texture alpha = 1.0 for opaque / rounded Win11 windows).
    // Skip texture fetches completely in the outer shadow/glow margin where card_mask == 0.
    float3 card_rgb = float3(0.0, 0.0, 0.0);
    if (card_mask > 0.001) {
        if (has_texture > 0.5) {
            card_rgb = sampleCardOpaqueSanitized(i.uv, uv_dx, uv_dy);
            card_rgb = lerp(card_rgb, card_rgb * 0.65, saturate(dim));
        } else {
            float grad = saturate(i.uv.y);
            float3 top_col = float3(0.165, 0.185, 0.235);
            float3 bot_col = float3(0.100, 0.115, 0.155);
            card_rgb = lerp(top_col, bot_col, grad);
            float2 centered = i.uv - 0.5;
            float radial = 1.0 - saturate(dot(centered, centered) * 1.4);
            card_rgb += radial * 0.025;
            card_rgb = lerp(card_rgb, card_rgb * 0.72, saturate(dim));
        }

        // Subtle 1px inner glass rim (gated by elevation so 100% scale handoff has zero rim pop)
        float inner_rim = smoothstep(-1.5, -0.5, d) * (1.0 - smoothstep(-0.2, 0.6, d));
        float rim_strength = lerp(0.22, 0.10, saturate(i.uv.y)) * saturate(elev * 1.5);
        card_rgb = lerp(card_rgb, float3(1.0, 1.0, 1.0), inner_rim * rim_strength);
    }

    // Premultiplied compositing: shadow -> outer selection glow -> card -> crisp solid selection border
    float3 out_rgb = float3(0.0, 0.0, 0.0);
    float out_a = shadow_alpha;
    float3 sel_blue = float3(0.18, 0.50, 0.99);

    if (hl > 0.005) {
        float halo_t = max(d - 2.8, 0.0) / 5.5;
        float glow_a = hl * 0.36 * exp(-halo_t * halo_t);
        out_rgb = sel_blue * glow_a + out_rgb * (1.0 - glow_a);
        out_a = glow_a + out_a * (1.0 - glow_a);
    }

    out_rgb = card_rgb * card_mask + out_rgb * (1.0 - card_mask);
    out_a = card_mask + out_a * (1.0 - card_mask);

    if (hl > 0.005) {
        float inner_edge = smoothstep(-1.4, -0.2, d);
        float outer_edge = 1.0 - smoothstep(2.6, 3.8, d);
        float ring_a = hl * inner_edge * outer_edge;
        out_rgb = sel_blue * ring_a + out_rgb * (1.0 - ring_a);
        out_a = ring_a + out_a * (1.0 - ring_a);
    }

    return float4(out_rgb * a, out_a * a);
}

// Fast Early-Z opaque interior pass for cards strictly inside their rounded corners & edge margin.
// Receives `inset_px` in `corner_radius` and depth via D3D11 viewport `MinDepth` (`pos.z = 0.0`).
VSOut VSCardInterior(uint id : SV_VertexID) {
    VSOut o;
    float2 c = kCorners[id];
    float inset = max(corner_radius, 0.0);
    float2 inner_min = rect_px.xy + inset;
    float2 inner_size = max(rect_px.zw - inset * 2.0, float2(0.0, 0.0));
    float2 px = inner_min + c * inner_size;

    float2 ndc;
    ndc.x = (px.x / max(screen_size.x, 1.0)) * 2.0 - 1.0;
    ndc.y = 1.0 - (px.y / max(screen_size.y, 1.0)) * 2.0;

    o.pos = float4(ndc, 0.0, 1.0);
    o.px = px;
    o.uv = (px - rect_px.xy) / max(rect_px.zw, float2(1.0, 1.0));
    return o;
}

float4 PSCardInterior(VSOut i) : SV_Target {
    float3 card_rgb;
    if (has_texture > 0.5) {
        card_rgb = card_tex.Sample(linear_clamp, i.uv).rgb;
        card_rgb = lerp(card_rgb, card_rgb * 0.65, saturate(dim));
    } else {
        float grad = saturate(i.uv.y);
        float3 top_col = float3(0.165, 0.185, 0.235);
        float3 bot_col = float3(0.100, 0.115, 0.155);
        card_rgb = lerp(top_col, bot_col, grad);
        float2 centered = i.uv - 0.5;
        float radial = 1.0 - saturate(dot(centered, centered) * 1.4);
        card_rgb += radial * 0.025;
        card_rgb = lerp(card_rgb, card_rgb * 0.72, saturate(dim));
    }
    return float4(card_rgb, 1.0);
}
