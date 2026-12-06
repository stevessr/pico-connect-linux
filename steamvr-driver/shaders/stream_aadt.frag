#version 450

// PICO Connect Linux Streaming ET-AADT Forward Compression Shader
//
// Exact mathematical inverse of HMD `AADTModuleGLES` (`PipeConfig[0] = 4`):
//   1. Vertex shader `VS 0x3387be` (ET-AADT piecewise-linear warp around `gaze`)
//      - large_size == 0 (render_w < 3000):  center slope 4/3, outer slope 4/5  -> effective = render / 2
//      - large_size == 1 (render_w >= 3000): center slope 8/5, outer slope 16/25 -> effective = render * 5 / 12
//   2. Mesh `MeshUtils::CalculateExpansionUV` (fixed-foveated quadratic+linear warp)
//      - center [0.25..0.75] slope 3/2, outer [0..0.25] & [0.75..1] quadratic 2*u^2
//
// Uses analytic Jacobian-adaptive 4x4 supersampled box filtering (`dFdx`/`dFdy`) over each
// output pixel's exact warped footprint in the high-res SteamVR eye texture (e.g. 4056x4056 or
// 5292x5292 -> 1472x1472/1600x1600 without mipmaps) to eliminate periphery/floor aliasing shimmer.

layout(set = 0, binding = 0) uniform sampler2D u_eye_tex;

layout(push_constant) uniform StreamAadtPush {
    vec4 bounds;       // uMin, uMax, vMin, vMax
    vec2 gaze;         // normalized 0..1 gaze point (0.5, 0.5 when fixed-foveated)
    int large_size;    // 1 if render_width >= 3000 else 0
    int decode_srgb;   // 1 if source view is UNORM holding sRGB values (needs sRGB->linear before SRGB RT)
    int aadt_mode;     // 0 = ET-AADT + Fixed-AADT Curve 1, 1 = Fixed-AADT only (10.6.6 Curve 1/2), 2 = plain copy
} pc;

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

float inv_et_aadt(float y, float g, int large_size) {
    float lo = g - 0.1875;
    float hi = g + 0.1875;
    if (large_size != 0) {
        float y_lo = 0.64 * lo;
        float y_hi = y_lo + 0.6;
        if (y < y_lo) {
            return y * 1.5625;
        } else if (y <= y_hi) {
            return lo + (y - y_lo) * 0.625;
        } else {
            return hi + (y - y_hi) * 1.5625;
        }
    } else {
        float y_lo = 0.8 * lo;
        float y_hi = y_lo + 0.5;
        if (y < y_lo) {
            return y * 1.25;
        } else if (y <= y_hi) {
            return lo + (y - y_lo) * 0.75;
        } else {
            return hi + (y - y_hi) * 1.25;
        }
    }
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
    vec3 lo = c / 12.92;
    vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(lo, hi, step(vec3(0.04045), c));
}

vec3 fetch_linear(vec2 uv) {
    vec3 rgb = clamp(texture(u_eye_tex, uv).rgb, vec3(0.0), vec3(1.0));
    if (pc.decode_srgb != 0) {
        rgb = srgb_to_linear(rgb);
    }
    return rgb;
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
        vec2 g = clamp(pc.gaze, vec2(0.1875), vec2(0.8125));
        vec2 mesh_uv = vec2(
            inv_et_aadt(in_uv.x, g.x, pc.large_size),
            inv_et_aadt(in_uv.y, g.y, pc.large_size)
        );
        screen_uv = vec2(
            inv_fixed_aadt(clamp(mesh_uv.x, 0.0, 1.0)),
            inv_fixed_aadt(clamp(mesh_uv.y, 0.0, 1.0))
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
    float max_span = max(length(dx * tex_sz), length(dy * tex_sz));

    vec3 acc = vec3(0.0);
    if (max_span <= 1.25) {
        // Near 1:1 native sampling in fovea center: single hardware bilinear tap preserves maximum sharpness
        acc = fetch_linear(sample_uv);
    } else if (max_span <= 2.75) {
        // Moderate minification (1.25x..2.75x): 2x2 stratified supersampling (+/-0.25 px)
        const float o[2] = float[2](-0.25, 0.25);
        for (int j = 0; j < 2; ++j) {
            for (int i = 0; i < 2; ++i) {
                acc += fetch_linear(clamp(sample_uv + dx * o[i] + dy * o[j], vec2(0.0), vec2(1.0)));
            }
        }
        acc *= 0.25;
    } else {
        // Strong minification in outer periphery/floor (2.75x..16x): 4x4 stratified box filter
        const float o[4] = float[4](-0.375, -0.125, 0.125, 0.375);
        for (int j = 0; j < 4; ++j) {
            for (int i = 0; i < 4; ++i) {
                acc += fetch_linear(clamp(sample_uv + dx * o[i] + dy * o[j], vec2(0.0), vec2(1.0)));
            }
        }
        acc *= 0.0625;
    }

    out_color = vec4(acc, 1.0);
}
