// Decoder NV12 (sampled through a YCbCr conversion: BT.709 limited range ->
// R'G'B') -> the sRGB wall image. The hardware re-encodes to sRGB on write,
// so decode the sRGB curve first: the wall gets the desktop's exact pixels.
//
// Wall pixel -> stream pixel goes through the foveation warp (fovea.h,
// fovea_math.h's to_dest), per axis: {S, D, a, F} and dl. Without foveation
// it is a plain scale (a = F = dl = 0, D = the stream size), and for a
// letterboxed picture dl is the border.
#version 450
layout(set = 0, binding = 0) uniform sampler2D tex;
layout(push_constant) uniform PC {
    vec4 ax;       // x: wall size, picture size, fovea start, fovea size (pixels)
    vec4 ay;       // y: the same
    vec2 dl;       // picture pixels before the fovea (x, y)
    vec2 inv_tex;  // 1 / decoder buffer size (pixels)
    vec2 maxd;     // last picture pixel centre (keeps the strip below out of the filter)
} pc;
layout(location = 0) out vec4 color;
vec3 to_linear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c));
}
float to_dest(float s, vec4 p, float dl) {
    float dr = p.y - dl - p.w, sr = p.x - p.z - p.w;
    if (s < p.z) return p.z > 0.0 ? s * dl / p.z : 0.0;
    if (s < p.z + p.w) return dl + (s - p.z);
    return dl + p.w + (sr > 0.0 ? (s - p.z - p.w) * dr / sr : 0.0);
}
void main() {
    vec2 d = vec2(to_dest(gl_FragCoord.x, pc.ax, pc.dl.x), to_dest(gl_FragCoord.y, pc.ay, pc.dl.y));
    d = clamp(d, vec2(0.5), pc.maxd);
    vec3 rgb = clamp(texture(tex, d * pc.inv_tex).rgb, 0.0, 1.0);
    color = vec4(to_linear(rgb), 1.0);
}
