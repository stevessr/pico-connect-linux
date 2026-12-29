#version 450

// PICO Space Pro DP-VR 457-bit In-Frame Metadata Pixel Shader
// Bit-exact port of official PICO Connect v20.6.7.8 `VideoProcessMetaData` DXBC shader:
//   - Draws 457 pixels per eye (1 byte 0xAA sync + 56 bytes pose/fov/gaze + 1 odd-parity bit)
//     as pure white (1,1,1,1) for bit 1 and pure black (0,0,0,1) for bit 0.
//   - Pass 1 (Top 2 rows):    viewport y=0..2,    layout_info.z = 0.0    -> row 0 = bits, row 1 = black guard
//   - Pass 2 (Bottom 2 rows): viewport y=2802..4, layout_info.z = 2804.0 -> row 2802 = black guard, row 2803 = bits

layout(set = 0, binding = 0, std140) uniform MetadataUbo {
    uvec4 words[8];    // 32 uint32: [0..15] left eye, [16..31] right eye
    vec4 layout_info;  // x = origin_x, y = eye_width (2588.0), z = unused, w = 0.0
} u_meta;

layout(push_constant) uniform MetaPush {
    float target_y;    // 0.0 (top) or swap_h (bottom)
} pc;

layout(location = 0) out vec4 out_color;

void main() {
    if (abs(gl_FragCoord.y - pc.target_y) < 1.0) {
        float local_x = gl_FragCoord.x - u_meta.layout_info.x;
        uint eye = (local_x >= u_meta.layout_info.y) ? 1u : 0u;
        float eye_x = local_x - float(eye) * u_meta.layout_info.y;
        uint bit_idx = uint(floor(max(eye_x, 0.0)));
        if (bit_idx < 457u) {
            uint word_idx = eye * 16u + (bit_idx >> 5u);
            uvec4 vec_word = u_meta.words[word_idx >> 2u];
            uint lane = word_idx & 3u;
            uint word = (lane == 0u) ? vec_word.x
                      : (lane == 1u) ? vec_word.y
                      : (lane == 2u) ? vec_word.z
                                     : vec_word.w;
            float bit_val = float((word >> (bit_idx & 31u)) & 1u);
            out_color = vec4(bit_val, bit_val, bit_val, 1.0);
            return;
        }
    }
    out_color = vec4(0.0, 0.0, 0.0, 1.0);
}
