// Fullscreen triangle + the few pixel shaders the capture path needs.
cbuffer C : register(b0) {
    float2 srcSize; float2 invSrc;
    float4 rect;        // cursor quad in NDC: x, y, w, h
    float  hdrScale;    // >0: scRGB input, multiply by this to get SDR white = 1
    float  sharp;       // 0: 1:1 copy, 1: bicubic, 2: wide box for big reductions
    float2 step;        // source texels per output pixel
};
Texture2D    t0 : register(t0);
SamplerState s0 : register(s0);
struct V { float4 p : SV_Position; float2 uv : TEXCOORD0; };

V vs_full(uint i : SV_VertexID) {
    V o; o.uv = float2((i << 1) & 2, i & 2); o.p = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1); return o;
}
V vs_quad(uint i : SV_VertexID) {
    V o; o.uv = float2(i & 1, i >> 1); o.p = float4(rect.x + o.uv.x * rect.z, rect.y - o.uv.y * rect.w, 0, 1); return o;
}

float3 fetch(float2 uv) { return t0.SampleLevel(s0, uv, 0).rgb; }

// 9-tap Catmull-Rom: keeps HUD text crisp when 1440p goes to 1080p.
float3 bicubic(float2 uv) {
    float2 p = uv * srcSize, c = floor(p - .5) + .5, f = p - c;
    float2 w0 = f * (-.5 + f * (1 - .5 * f)), w1 = 1 + f * f * (-2.5 + 1.5 * f), w2 = f * (.5 + f * (2 - 1.5 * f)), w3 = f * f * (-.5 + .5 * f);
    float2 w12 = w1 + w2, a = (c - 1) * invSrc, b = (c + w2 / w12) * invSrc, d = (c + 2) * invSrc;
    float3 r = fetch(float2(a.x, a.y)) * w0.x * w0.y + fetch(float2(b.x, a.y)) * w12.x * w0.y + fetch(float2(d.x, a.y)) * w3.x * w0.y
             + fetch(float2(a.x, b.y)) * w0.x * w12.y + fetch(float2(b.x, b.y)) * w12.x * w12.y + fetch(float2(d.x, b.y)) * w3.x * w12.y
             + fetch(float2(a.x, d.y)) * w0.x * w3.y + fetch(float2(b.x, d.y)) * w12.x * w3.y + fetch(float2(d.x, d.y)) * w3.x * w3.y;
    return r;
}
float3 toSrgb(float3 c) { return c <= .0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1 / 2.4) - .055; }

float4 ps_scale(V i) : SV_Target {
    float3 c;
    if (sharp < .5) c = fetch(i.uv);
    else if (sharp < 1.5) c = bicubic(i.uv);
    else {
        c = 0; float2 s = step * invSrc * .25;
        [unroll] for (int y = -1; y <= 1; y += 2) [unroll] for (int x = -1; x <= 1; x += 2) c += fetch(i.uv + s * float2(x, y));
        c *= .25;
    }
    if (hdrScale > 0) {
        c = max(c, 0) * hdrScale;
        float m = max(c.r, max(c.g, c.b));              // roll highlights off instead of clipping them
        if (m > .8) c *= (.8 + .2 * (1 - exp(-(m - .8) / .2 * .5))) / m;
        c = toSrgb(c);
    }
    return float4(saturate(c), 1);
}
float4 ps_copy(V i) : SV_Target { return t0.SampleLevel(s0, i.uv, 0); }
// BT.709, limited range
float  ps_y(V i) : SV_Target { return dot(fetch(i.uv), float3(.182586, .614231, .062007)) + 16. / 255; }
float2 ps_uv(V i) : SV_Target {
    float3 c = fetch(i.uv);
    return float2(dot(c, float3(-.100644, -.338572, .439216)), dot(c, float3(.439216, -.398942, -.040274))) + 128. / 255;
}
