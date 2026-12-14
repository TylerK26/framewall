// framewall (Windows): the wall picture to NV12, BT.709 limited range, with
// the foveation warp (framewall_proto::fovea, the same piecewise-linear map
// per axis). Unfoveated streams use the identity warp. Also draws the mouse
// pointer over the wall.

Texture2D image : register(t0);
SamplerState samp : register(s0);

cbuffer warp : register(b0) {
    float4 fov_x;   // source size, picture size, fovea start, fovea size (pixels), horizontally
    float4 fov_y;   // the same, vertically
    float4 fov_d;   // picture pixels before the fovea (x, y), unused, unused
};

struct vs_out {
    float4 pos : SV_Position;   // render target pixel centre in pixel shaders
    float2 uv : TEXCOORD0;
};

// A triangle covering the viewport.
vs_out main_vs(uint id : SV_VertexID) {
    vs_out o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

// The pointer (viewport = its rectangle).
float4 cursor_ps(vs_out i) : SV_Target {
    return image.Sample(samp, i.uv);
}

float fov_src(float d, float4 p, float dl) {
    float dr = p.y - dl - p.w;
    float sr = p.x - p.z - p.w;
    if (d < dl) return dl > 0.0 ? d * p.z / dl : 0.0;
    if (d < dl + p.w) return p.z + (d - dl);
    return p.z + p.w + (dr > 0.0 ? (d - dl - p.w) * sr / dr : 0.0);
}

// Source pixels per picture pixel at d.
float fov_step(float d, float4 p, float dl) {
    if (d < dl) return dl > 0.0 ? p.z / dl : 1.0;
    if (d < dl + p.w) return 1.0;
    float dr = p.y - dl - p.w;
    return dr > 0.0 ? (p.x - p.z - p.w) / dr : 1.0;
}

float3 fov_tap(float2 s, float2 size) {
    return image.SampleLevel(samp, s / size, 0).rgb;
}

float3 fov_sample(float2 d) {
    float2 size = float2(fov_x.x, fov_y.x);
    float2 s = float2(fov_src(d.x, fov_x, fov_d.x), fov_src(d.y, fov_y, fov_d.y));
    float2 st = float2(fov_step(d.x, fov_x, fov_d.x), fov_step(d.y, fov_y, fov_d.y));
    if (max(st.x, st.y) < 1.25) {
        return fov_tap(s, size);
    }
    // Squeezed: average four bilinear taps over the pixel's footprint.
    float2 o = st * 0.25;
    return 0.25 * (fov_tap(s + float2(-o.x, -o.y), size) + fov_tap(s + float2(o.x, -o.y), size) +
                   fov_tap(s + float2(-o.x, o.y), size) + fov_tap(s + float2(o.x, o.y), size));
}

// BT.709, limited range.
static const float3 Y_VEC = float3(0.2126, 0.7152, 0.0722) * (219.0 / 255.0);
static const float3 U_VEC = float3(-0.114572, -0.385428, 0.5) * (224.0 / 255.0);
static const float3 V_VEC = float3(0.5, -0.454153, -0.045847) * (224.0 / 255.0);

float y_ps(vs_out i) : SV_Target {
    float3 rgb = saturate(fov_sample(i.pos.xy));
    return dot(Y_VEC, rgb) + 16.0 / 255.0;
}

float2 uv_ps(vs_out i) : SV_Target {
    // This chroma sample covers 2x2 picture pixels around c.
    float2 c = i.pos.xy * 2.0;
    float3 rgb = saturate((fov_sample(c + float2(-0.5, -0.5)) + fov_sample(c + float2(0.5, 0.5))) * 0.5);
    return float2(dot(U_VEC, rgb), dot(V_VEC, rgb)) + 128.0 / 255.0;
}
