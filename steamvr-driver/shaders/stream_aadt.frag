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
// Each output pixel is box-filtered over its footprint in the high-res SteamVR eye texture
// (`dFdx`/`dFdy`, 1 / 2x2 / 4x4 taps) since SteamVR swapchains have no mipmaps.

// Fork modes: legacy Fixed-AADT Curve 1/2 and plain copy retain their original paths.

layout(set = 0, binding = 0) uniform sampler2D u_eye_tex;

layout(push_constant) uniform StreamAadtPush {
    vec4 bounds;       // uMin, uMax, vMin, vMax
    vec2 gaze;         // normalized 0..1 gaze point (0.5, 0.5 when fixed-foveated)
    int large_size;    // 1 if render_width >= 3000 else 0
    int decode_srgb;   // 1 if source view is UNORM holding sRGB values (needs sRGB->linear before SRGB RT)
    int aadt_mode;     // 0 = ET-AADT + Fixed-AADT Curve 1, 1 = Fixed-AADT only (10.6.6 Curve 1/2), 2 = plain copy
    int overlay;       // use straight-alpha filtering only for blended layers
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

// Screen position of vertex i (0..30) of the headset mesh: k/32 for k = 0,2,3..30,32.
float mesh_node(int i) {
    int k = (i == 0) ? 0 : ((i == 30) ? 32 : i + 1);
    return float(k) / 32.0;
}

// Screen position s whose image UV on the headset is y.
float inv_mesh(float y, float g, int large_size) {
    int lo = 0;
    int hi = 30;
    float v0 = et_aadt(fixed_aadt(0.0), g, large_size);
    float v1 = et_aadt(fixed_aadt(1.0), g, large_size);
    // 30 intervals bisect to hi - lo == 1 in at most 5 iterations (vs up to 30 linear steps).
    for (int k = 0; k < 5 && hi - lo > 1; ++k) {
        int mid = (lo + hi) >> 1;
        float vm = et_aadt(fixed_aadt(mesh_node(mid)), g, large_size);
        if (y <= vm) {
            hi = mid;
            v1 = vm;
        } else {
            lo = mid;
            v0 = vm;
        }
    }
    float s0 = mesh_node(lo);
    float s1 = mesh_node(hi);
    return clamp(s0 + (y - v0) / max(v1 - v0, 1e-6) * (s1 - s0), 0.0, 1.0);
}

float inv_fixed_aadt(float v) {
    if (v <= 0.125) {
        return sqrt(max(v * 0.5, 0.0));
    } else if (v <= 0.875) {
        return (v - 0.125) * 0.6666666865348816 + 0.25;
    } else {
        return 1.0 - sqrt(max((1.0 - v) * 0.5, 0.0));
    }
}

float inv_fixed_aadt_curve2(float v) {
    // Exact inverse of 10.6.6 MeshUtils::CalculateExpansionUVCurve2:
    // lo = 0.325, hi = 0.675, y_lo = 2/11, y_hi = 9/11, a = (2/11) / 0.325^2 = 1.7213555675
    const float y_lo = 0.1818181872367859;
    const float y_hi = 0.8181818127632141;
    const float inv_a = 0.5809375047683716; // 0.325 * 0.325 * 5.5
    if (v <= y_lo) {
        return sqrt(max(v * inv_a, 0.0));
    } else if (v <= y_hi) {
        return (v - y_lo) * 0.55 + 0.325;
    } else {
        return 1.0 - sqrt(max((1.0 - v) * inv_a, 0.0));
    }
}

vec3 srgb_to_linear(vec3 c) {
    c = clamp(c, vec3(0.0), vec3(1.0));
    vec3 t = (c + 0.055) / 1.055;
    vec3 s = sqrt(t);
    // Max float error < 1.14e-4 on [0.04045, 1]; 0-ULP roundtrip on all 256 8-bit sRGB codes.
    vec3 hi = (t * t) * (0.097278658 + 1.009467675 * s - 0.106859884 * t);
    return mix(c / 12.92, hi, step(vec3(0.04045), c));
}

// RGBA: alpha matters for overlay layers, which are blended over the scene.
vec4 fetch_linear(vec2 uv) {
    vec4 rgba = texture(u_eye_tex, uv);
    if (pc.decode_srgb != 0) {
        rgba.rgb = srgb_to_linear(clamp(rgba.rgb, vec3(0.0), vec3(1.0)));
    }
    return rgba;
}

// Averaging taps of an overlay must weight colour by alpha: a transparent texel's colour is
// meaningless (often black) and would darken the overlay's edges.
vec4 premul(vec4 c) {
    return pc.overlay != 0 ? vec4(c.rgb * c.a, c.a) : c;
}

void main() {
    vec2 screen_uv;
    if (pc.aadt_mode == 2) {
        // Plain copy: uniformly-sampled frame with no AADT warp.
        screen_uv = in_uv;
    } else if (pc.aadt_mode == 1) {
        // Fixed-AADT only (10.6.6 / PICO 4 Ultra): Curve 1 (< 3000) or Curve 2 (>= 3000).
        if (pc.large_size != 0) {
            screen_uv = vec2(
                inv_fixed_aadt_curve2(clamp(in_uv.x, 0.0, 1.0)),
                inv_fixed_aadt_curve2(clamp(in_uv.y, 0.0, 1.0))
            );
        } else {
            screen_uv = vec2(
                inv_fixed_aadt(clamp(in_uv.x, 0.0, 1.0)),
                inv_fixed_aadt(clamp(in_uv.y, 0.0, 1.0))
            );
        }
    } else {
        vec2 g = clamp(pc.gaze, vec2(0.375), vec2(0.625));
        screen_uv = vec2(
            inv_mesh(in_uv.x, g.x, pc.large_size),
            inv_mesh(in_uv.y, g.y, pc.large_size)
        );
    }
    vec2 sample_uv = vec2(
        mix(pc.bounds.x, pc.bounds.y, clamp(screen_uv.x, 0.0, 1.0)),
        mix(pc.bounds.z, pc.bounds.w, clamp(screen_uv.y, 0.0, 1.0))
    );

    // Analytic pixel footprint in source texture UV space (no mipmaps on SteamVR swapchains).
    vec2 dx = dFdx(sample_uv);
    vec2 dy = dFdy(sample_uv);
    vec2 tex_sz = vec2(textureSize(u_eye_tex, 0));
    float span_x = abs(dx.x) * tex_sz.x + abs(dy.x) * tex_sz.x;
    float span_y = abs(dx.y) * tex_sz.y + abs(dy.y) * tex_sz.y;
    int nx = span_x <= 1.25 ? 1 : (span_x <= 2.75 ? 2 : 4);
    int ny = span_y <= 1.25 ? 1 : (span_y <= 2.75 ? 2 : 4);

    vec4 acc = vec4(0.0);
    if (nx == 1 && ny == 1) {
        // Near 1:1 native sampling in fovea center: single hardware bilinear tap preserves maximum sharpness.
        acc = fetch_linear(sample_uv);
    } else if (pc.overlay != 0) {
        float inv_nx = 1.0 / float(nx);
        float inv_ny = 1.0 / float(ny);
        for (int j = 0; j < ny; ++j) {
            float oy = (float(j) + 0.5) * inv_ny - 0.5;
            for (int i = 0; i < nx; ++i) {
                float ox = (float(i) + 0.5) * inv_nx - 0.5;
                vec4 s = fetch_linear(clamp(sample_uv + dx * ox + dy * oy, vec2(0.0), vec2(1.0)));
                acc += vec4(s.rgb * s.a, s.a);
            }
        }
        acc *= inv_nx * inv_ny;
        // Back to straight alpha for the SRC_ALPHA / ONE_MINUS_SRC_ALPHA blend.
        acc.rgb = acc.a > 1e-5 ? acc.rgb / acc.a : vec3(0.0);
    } else {
        float inv_nx = 1.0 / float(nx);
        float inv_ny = 1.0 / float(ny);
        for (int j = 0; j < ny; ++j) {
            float oy = (float(j) + 0.5) * inv_ny - 0.5;
            for (int i = 0; i < nx; ++i) {
                float ox = (float(i) + 0.5) * inv_nx - 0.5;
                acc += fetch_linear(clamp(sample_uv + dx * ox + dy * oy, vec2(0.0), vec2(1.0)));
            }
        }
        acc *= inv_nx * inv_ny;
    }

    out_color = acc;
}
