#version 450

// PICO Connect Linux Streaming ET-AADT Forward Compression Shader
//
// Inverse of the headset's ET-AADT expansion (`AADTModuleGLES`, `PipeConfig[0] = 4`).
//
// The headset does not evaluate the warp per pixel: it draws a mesh (`MeshUtils::Init`, 32x32
// cells with grid lines 1 and 31 dropped -> 31x31 vertices at k/32, k = 0,2,3..30,32) whose
// vertex UVs are `CalculateExpansionUV` (fixed-foveated: 2u^2 below 0.25, slope 3/2 in the
// middle) followed by the ET-AADT vertex shader around the gaze (`large_size == 1`: slope 8/5
// inside gaze +/- 0.1875, 16/25 outside; else 4/3 and 4/5). Between vertices the GPU
// interpolates linearly, so per axis the headset maps screen position s to image UV by the
// piecewise-linear curve through the vertex values. We invert exactly that curve: with the
// gaze off the vertex grid, the warp's kinks fall inside a cell, and inverting the analytic
// warp instead displaces that cell by up to ~40 px and makes it ripple as the gaze moves.
//
// PICO Connect 10.6 (`aadt_mode` 1) draws Fixed-AADT alone, with the same mesh code but 48 cells
// (`MeshUtils` constructor of the 10.6.7 client; 20.x has 32). The knees of Curve 2 lie inside
// cells there, so the analytic inverse shows a kink of ~8 px at 0.325 and 0.675.
//
// Each output pixel is box-filtered over its footprint in the high-res SteamVR eye texture
// (`dFdx`/`dFdy`, 1 / 2x2 / 4x4 taps) since SteamVR swapchains have no mipmaps.

layout(set = 0, binding = 0) uniform sampler2D u_eye_tex;

layout(push_constant) uniform StreamAadtPush {
    vec4 bounds;       // uMin, uMax, vMin, vMax
    vec2 gaze;         // normalized 0..1 gaze point (0.5, 0.5 when fixed-foveated)
    int large_size;    // 1 if render_width >= 3000 else 0
    int decode_srgb;   // 1 if source view is UNORM holding sRGB values (needs sRGB->linear before SRGB RT)
    int aadt_mode;     // 0 = ET-AADT + Fixed-AADT Curve 1 (20.x), 1 = Fixed-AADT only (10.6 Curve 1/2)
    int blend_layer;   // 0 for the opaque scene, 1 for alpha-blended overlays
} pc;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

// Headset ET-AADT vertex shader, one axis.
float et_aadt(float u, float g, int large_size) {
    float near_b = g - 0.1875;
    float far_b = near_b + 0.375;
    if (large_size != 0) {
        if (u < near_b) return u * 0.64;
        if (u < far_b) return near_b * 0.64 + (u - near_b) * 1.6;
        return near_b * 0.64 + 0.6 + (u - far_b) * 0.64;
    }
    if (u < near_b) return u * 0.8;
    if (u < far_b) return near_b * 0.8 + (u - near_b) * (4.0 / 3.0);
    return near_b * 0.8 + 0.5 + (u - far_b) * 0.8;
}

// `MeshUtils::CalculateExpansionUV`, one axis.
float fixed_aadt(float s) {
    if (s < 0.25) return 2.0 * s * s;
    if (s > 0.75) return 1.0 - 2.0 * (1.0 - s) * (1.0 - s);
    return (s - 0.25) * 1.5 + 0.125;
}

// 10.6 `MeshUtils::CalculateExpansionUVCurve2`, one axis: knees at 0.325 / 0.675 and
// 2/11 / 9/11, a = (2/11) / 0.325^2.
float fixed_aadt_curve2(float s) {
    const float a = 1.7213555675;
    if (s < 0.325) return a * s * s;
    if (s > 0.675) return 1.0 - a * (1.0 - s) * (1.0 - s);
    return (s - 0.325) / 0.55 + 2.0 / 11.0;
}

// Image UV the headset gives a vertex at screen position s.
float expand(float s, float g) {
    if (pc.aadt_mode == 1) {
        return (pc.large_size != 0) ? fixed_aadt_curve2(s) : fixed_aadt(s);
    }
    return et_aadt(fixed_aadt(s), g, pc.large_size);
}

// Screen position of vertex i of the headset mesh: k/n for k = 0,2,3..n-2,n.
float mesh_node(int i, int n) {
    int k = (i == 0) ? 0 : ((i == n - 2) ? n : i + 1);
    return float(k) / float(n);
}

// Screen position s whose image UV on the headset is y.
float inv_mesh(float y, float g) {
    int n = (pc.aadt_mode == 1) ? 48 : 32;
    float s0 = 0.0;
    float v0 = 0.0;
    for (int i = 1; i <= n - 2; ++i) {
        float s1 = mesh_node(i, n);
        float v1 = expand(s1, g);
        if (y <= v1 || i == n - 2) {
            return clamp(s0 + (y - v0) / max(v1 - v0, 1e-6) * (s1 - s0), 0.0, 1.0);
        }
        s0 = s1;
        v0 = v1;
    }
    return 1.0;
}

vec3 srgb_to_linear(vec3 c) {
    vec3 lo = c / 12.92;
    vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(lo, hi, step(vec3(0.04045), c));
}

// RGBA: alpha matters for overlay layers, which are blended over the scene.
vec4 fetch_linear(vec2 uv) {
    vec4 rgba = clamp(texture(u_eye_tex, uv), vec4(0.0), vec4(1.0));
    // SteamVR can submit a scene with meaningful RGB but undefined/zero alpha.
    // Treat it as opaque before the downsampling filter weights any taps by alpha.
    if (pc.blend_layer == 0) {
        rgba.a = 1.0;
    }
    if (pc.decode_srgb != 0) {
        rgba.rgb = srgb_to_linear(rgba.rgb);
    }
    return rgba;
}

// Averaging taps of an overlay must weight colour by alpha: a transparent texel's colour is
// meaningless (often black) and would darken the overlay's edges.
vec4 premul(vec4 c) {
    return vec4(c.rgb * c.a, c.a);
}

void main() {
    vec2 g = clamp(pc.gaze, vec2(0.375), vec2(0.625)); // unused by the 10.6 curves
    vec2 screen_uv = vec2(inv_mesh(in_uv.x, g.x), inv_mesh(in_uv.y, g.y));
    vec2 sample_uv = vec2(
        mix(pc.bounds.x, pc.bounds.y, clamp(screen_uv.x, 0.0, 1.0)),
        mix(pc.bounds.z, pc.bounds.w, clamp(screen_uv.y, 0.0, 1.0))
    );

    // Analytic pixel footprint in source texture UV space (no mipmaps on SteamVR swapchains).
    vec2 dx = dFdx(sample_uv);
    vec2 dy = dFdy(sample_uv);
    vec2 tex_sz = vec2(textureSize(u_eye_tex, 0));
    float max_span = max(length(dx * tex_sz), length(dy * tex_sz));

    vec4 acc = vec4(0.0);
    if (max_span <= 1.25) {
        // Near 1:1 native sampling in fovea center: single hardware bilinear tap preserves maximum sharpness
        acc = fetch_linear(sample_uv);
    } else if (max_span <= 2.75) {
        // Moderate minification (1.25x..2.75x): 2x2 stratified supersampling (+/-0.25 px)
        const float o[2] = float[2](-0.25, 0.25);
        for (int j = 0; j < 2; ++j) {
            for (int i = 0; i < 2; ++i) {
                acc += premul(fetch_linear(clamp(sample_uv + dx * o[i] + dy * o[j], vec2(0.0), vec2(1.0))));
            }
        }
        acc *= 0.25;
    } else {
        // Strong minification in outer periphery/floor (2.75x..16x): 4x4 stratified box filter
        const float o[4] = float[4](-0.375, -0.125, 0.125, 0.375);
        for (int j = 0; j < 4; ++j) {
            for (int i = 0; i < 4; ++i) {
                acc += premul(fetch_linear(clamp(sample_uv + dx * o[i] + dy * o[j], vec2(0.0), vec2(1.0))));
            }
        }
        acc *= 0.0625;
    }
    if (max_span > 1.25) {
        // Back to straight alpha for the SRC_ALPHA / ONE_MINUS_SRC_ALPHA blend.
        acc.rgb = acc.a > 1e-5 ? acc.rgb / acc.a : vec3(0.0);
    }

    out_color = acc;
}
