cbuffer BlurParams : register(b0) {
    float2 texel_size;     // (1/w, 1/h) of src_tex (0,0 if full-res sharp for PSBackdrop)
    float  offset;         // Gaussian sigma for PSGaussianH/V, or blend_weight (0..1) for PSBackdrop
    float  backdrop_dim;   // material tint opacity for PSBackdrop
    float  backdrop_alpha; // output opacity for PSBackdrop
    float2 texel_size_b;   // (1/w, 1/h) of blur_b_tex for PSBackdrop bicubic upsample
    float  glass_t;        // normalized continuous 0..1 frost/vibrancy progress for PSBackdrop
};

Texture2D<float4> src_tex    : register(t0); // input for downsample/gaussian, or blur_a finer level for PSBackdrop
Texture2D<float4> blur_b_tex : register(t1); // blur_b coarser level for PSBackdrop
SamplerState linear_clamp    : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSFullscreen(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

// Clean anti-aliased 4-tap bilinear box downsample (zero Kawase ringing)
float4 PSDownsample(VSOut i) : SV_Target {
    float2 d = texel_size * 0.5;
    float3 sum = src_tex.Sample(linear_clamp, i.uv + float2(-d.x, -d.y)).rgb;
    sum       += src_tex.Sample(linear_clamp, i.uv + float2( d.x, -d.y)).rgb;
    sum       += src_tex.Sample(linear_clamp, i.uv + float2(-d.x,  d.y)).rgb;
    sum       += src_tex.Sample(linear_clamp, i.uv + float2( d.x,  d.y)).rgb;
    return float4(sum * 0.25, 1.0);
}

float4 gaussianBlur1D(float2 uv, float2 step_uv, float sigma_in) {
    float sigma = max(sigma_in, 0.35);
    int radius = min(12, max(1, (int)ceil(sigma * 3.0)));
    float inv_2sigma2 = 0.5 / (sigma * sigma);
    float3 sum = src_tex.Sample(linear_clamp, uv).rgb;
    float w_sum = 1.0;
    [loop]
    for (int k = 1; k <= radius; k += 2) {
        float fk1 = (float)k;
        float w1 = exp(-(fk1 * fk1) * inv_2sigma2);
        if (k + 1 <= radius) {
            float fk2 = fk1 + 1.0;
            float w2 = exp(-(fk2 * fk2) * inv_2sigma2);
            float w = w1 + w2;
            float off = (fk1 * w1 + fk2 * w2) / max(w, 1e-6);
            float2 d = step_uv * off;
            sum += (src_tex.Sample(linear_clamp, uv + d).rgb
                  + src_tex.Sample(linear_clamp, uv - d).rgb) * w;
            w_sum += 2.0 * w;
        } else {
            float2 d = step_uv * fk1;
            sum += (src_tex.Sample(linear_clamp, uv + d).rgb
                  + src_tex.Sample(linear_clamp, uv - d).rgb) * w1;
            w_sum += 2.0 * w1;
        }
    }
    return float4(sum / max(w_sum, 1e-5), 1.0);
}

float4 PSGaussianH(VSOut i) : SV_Target {
    return gaussianBlur1D(i.uv, float2(texel_size.x, 0.0), offset);
}

float4 PSGaussianV(VSOut i) : SV_Target {
    return gaussianBlur1D(i.uv, float2(0.0, texel_size.y), offset);
}

// 4-bilinear-tap C2-smooth cubic B-Spline upsample
float3 sampleBicubicBSpline(Texture2D<float4> tex, float2 uv, float2 inv_size) {
    float2 tex_size = 1.0 / max(inv_size, float2(1e-5, 1e-5));
    float2 p = uv * tex_size - 0.5;
    float2 f = frac(p);
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = (1.0 / 6.0) * (-f3 + 3.0 * f2 - 3.0 * f + 1.0);
    float2 w1 = (1.0 / 6.0) * ( 3.0 * f3 - 6.0 * f2 + 4.0);
    float2 w2 = (1.0 / 6.0) * (-3.0 * f3 + 3.0 * f2 + 3.0 * f + 1.0);
    float2 w3 = (1.0 / 6.0) * f3;

    float2 s0 = w0 + w1;
    float2 s1 = w2 + w3;
    float2 t0 = (floor(p) - 0.5 + w1 / max(s0, 1e-5)) * inv_size;
    float2 t1 = (floor(p) + 1.5 + w3 / max(s1, 1e-5)) * inv_size;

    float3 c00 = tex.Sample(linear_clamp, float2(t0.x, t0.y)).rgb;
    float3 c10 = tex.Sample(linear_clamp, float2(t1.x, t0.y)).rgb;
    float3 c01 = tex.Sample(linear_clamp, float2(t0.x, t1.y)).rgb;
    float3 c11 = tex.Sample(linear_clamp, float2(t1.x, t1.y)).rgb;

    return (c00 * s0.x + c10 * s1.x) * s0.y + (c01 * s0.x + c11 * s1.x) * s1.y;
}

float3 sampleBackdropLevel(Texture2D<float4> tex, float2 uv, float2 inv_size) {
    // All pyramid tiers (Half sigma=1.6, Quarter sigma=2.4, Eighth sigma=4.08) are already
    // smooth separable-Gaussian filtered with negligible high-frequency energy, so 1-tap
    // hardware bilinear avoids 4x-5x full-screen texture bandwidth on Intel UHD at 180Hz.
    return tex.Sample(linear_clamp, uv).rgb;
}

float4 PSBlit(VSOut i) : SV_Target {
    return src_tex.Sample(linear_clamp, i.uv);
}

float4 PSBackdrop(VSOut i) : SV_Target {
    float blend = saturate(offset);
    float gt = saturate(glass_t);
    float3 col_a = sampleBackdropLevel(src_tex, i.uv, texel_size);
    float3 blur_rgb;
    if (blend <= 0.0005) {
        blur_rgb = col_a;
    } else if (blend >= 0.9995) {
        blur_rgb = sampleBackdropLevel(blur_b_tex, i.uv, texel_size_b);
    } else {
        float3 col_b = sampleBackdropLevel(blur_b_tex, i.uv, texel_size_b);
        blur_rgb = lerp(col_a, col_b, blend);
    }

    // 1. Apple CoreAnimation colorSaturate(1.80) vibrancy smoothly tracking glass_t across 0..1
    float luma = dot(blur_rgb, float3(0.2126, 0.7152, 0.0722));
    float3 vibrant = saturate(lerp(float3(luma, luma, luma), blur_rgb, 1.0 + 0.80 * gt));

    // 2. Translucent frosted glass material surface smoothly tracking glass_t across 0..1
    float3 material = lerp(vibrant, vibrant * 0.86 + 0.065, 0.32 * gt);
    float3 frost_tint = lerp(float3(0.10, 0.11, 0.14), float3(0.18, 0.20, 0.24), smoothstep(0.20, 0.80, luma));
    float tint_a = saturate(backdrop_dim * 1.25);
    float3 rgb = lerp(material, frost_tint, tint_a);

    // 3. Subtle anti-banding dither scaled by glass_t
    float dither = frac(sin(dot(floor(i.pos.xy), float2(12.9898, 78.233))) * 43758.5453) - 0.5;
    rgb = saturate(rgb + dither * (0.004 * gt));

    float a = saturate(backdrop_alpha);
    return float4(rgb * a, a);
}
