cbuffer EguiLocals : register(b0) {
    float2 screen_size;
    float2 _pad;
};

struct VsIn {
    float2 pos   : POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

struct VsOut {
    float4 pos   : SV_POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

VsOut vs_main(VsIn inp) {
    VsOut o;
    o.pos = float4(
        2.0 * inp.pos.x / screen_size.x - 1.0,
        1.0 - 2.0 * inp.pos.y / screen_size.y,
        0.0,
        1.0
    );
    o.uv = inp.uv;
    o.color = inp.color;
    return o;
}

Texture2D texColor : register(t0);
SamplerState sampColor : register(s0);

// Jimenez 2014 Interleaved Gradient Noise (matches egui-wgpu 0.38 dithering)
float interleaved_gradient_noise(float2 n) {
    float f = 0.06711056 * n.x + 0.00583715 * n.y;
    return frac(52.9829189 * frac(f));
}

float4 ps_main(VsOut inp) : SV_TARGET {
    float4 tex_gamma = texColor.Sample(sampColor, inp.uv);
    float4 out_color = inp.color * tex_gamma;
    float noise = (interleaved_gradient_noise(inp.pos.xy) - 0.5) * 0.95;
    out_color.rgb = saturate(out_color.rgb + (noise / 255.0) * step(0.001, out_color.a));
    return out_color;
}
