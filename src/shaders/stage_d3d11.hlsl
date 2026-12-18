cbuffer StageParams : register(b0) {
    float4 verts[4];
    float4 cOffset;
    float4 cR;
    float4 cG;
    float4 cB;
    float4 lumaSize;   // (w, h, 1/w, 1/h)
    float4 flags;      // (bicubic_en, bicubic_chroma_en, 0, 0)
};

struct VsOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint vid : SV_VertexID) {
    VsOut o;
    float4 v = verts[vid];
    o.pos = float4(v.xy, 0.0, 1.0);
    o.uv  = v.zw;
    return o;
}

Texture2D texY : register(t0);
Texture2D texU : register(t1);
Texture2D texV : register(t2);
SamplerState sampLinear : register(s0);
SamplerState sampPoint  : register(s1);

// Exact 5-Tap Fast Hardware-Bilinear Catmull-Rom Bicubic (MJP / Jorge Jimenez):
// Reconstructs crisp cubic edges when downscaling 2556x1179 -> 1920x1080 with exact 1.0 DC gain!
float sample_catmull_rom_r(Texture2D tex, float2 uv, float2 texSize, float2 invTexSize) {
    float2 samplePos = uv * texSize;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;

    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, 1e-5);

    float2 texPos0  = (texPos1 - 1.0) * invTexSize;
    float2 texPos3  = (texPos1 + 2.0) * invTexSize;
    float2 texPos12 = (texPos1 + offset12) * invTexSize;

    float result = 0.0;
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos0.y)).r  * (w12.x * w0.y);
    result += tex.Sample(sampLinear, float2(texPos0.x,  texPos12.y)).r * (w0.x  * w12.y);
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos12.y)).r * (w12.x * w12.y);
    result += tex.Sample(sampLinear, float2(texPos3.x,  texPos12.y)).r * (w3.x  * w12.y);
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos3.y)).r  * (w12.x * w3.y);

    float wSum = w12.x * (w0.y + w12.y + w3.y) + (w0.x + w3.x) * w12.y;
    return saturate(result / max(wSum, 1e-5));
}

float3 sample_catmull_rom_rgb(Texture2D tex, float2 uv, float2 texSize, float2 invTexSize) {
    float2 samplePos = uv * texSize;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;

    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, 1e-5);

    float2 texPos0  = (texPos1 - 1.0) * invTexSize;
    float2 texPos3  = (texPos1 + 2.0) * invTexSize;
    float2 texPos12 = (texPos1 + offset12) * invTexSize;

    float3 result = 0.0;
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos0.y)).rgb  * (w12.x * w0.y);
    result += tex.Sample(sampLinear, float2(texPos0.x,  texPos12.y)).rgb * (w0.x  * w12.y);
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos12.y)).rgb * (w12.x * w12.y);
    result += tex.Sample(sampLinear, float2(texPos3.x,  texPos12.y)).rgb * (w3.x  * w12.y);
    result += tex.Sample(sampLinear, float2(texPos12.x, texPos3.y)).rgb  * (w12.x * w3.y);

    float wSum = w12.x * (w0.y + w12.y + w3.y) + (w0.x + w3.x) * w12.y;
    return saturate(result / max(wSum, 1e-5));
}

float4 ps_yuv(VsOut inp) : SV_TARGET {
    float y, u, v;
    if (flags.x > 0.5) {
        y = sample_catmull_rom_r(texY, inp.uv, lumaSize.xy, lumaSize.zw);
        if (cOffset.w > 0.5) {
            float2 uv_s = texU.Sample(sampLinear, inp.uv).rg;
            u = uv_s.r;
            v = uv_s.g;
        } else if (flags.y > 0.5) {
            u = sample_catmull_rom_r(texU, inp.uv, lumaSize.xy, lumaSize.zw);
            v = sample_catmull_rom_r(texV, inp.uv, lumaSize.xy, lumaSize.zw);
        } else {
            u = texU.Sample(sampLinear, inp.uv).r;
            v = texV.Sample(sampLinear, inp.uv).r;
        }
    } else {
        y = texY.Sample(sampPoint, inp.uv).r;
        if (cOffset.w > 0.5) {
            float2 uv_s = texU.Sample(sampPoint, inp.uv).rg;
            u = uv_s.r;
            v = uv_s.g;
        } else {
            u = texU.Sample(sampPoint, inp.uv).r;
            v = texV.Sample(sampPoint, inp.uv).r;
        }
    }
    float3 yuv = float3(y, u, v) + cOffset.xyz;
    float3 rgb = float3(dot(yuv, cR.xyz), dot(yuv, cG.xyz), dot(yuv, cB.xyz));
    return float4(saturate(rgb), 1.0);
}

float4 ps_rgba(VsOut inp) : SV_TARGET {
    float3 rgb = (flags.x > 0.5)
        ? sample_catmull_rom_rgb(texY, inp.uv, lumaSize.xy, lumaSize.zw)
        : texY.Sample(sampPoint, inp.uv).rgb;
    return float4(rgb, 1.0);
}
