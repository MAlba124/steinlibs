#version 460
#extension GL_EXT_nonuniform_qualifier : require

// The blur path, see stein_gpu::blur. One step of a dual filter blur
// (Bjorge, SIGGRAPH 2015): five taps going down a level, eight going up,
// every tap between texels so the linear sampler averages four.

// Mirrors stein_gpu::blur::BlurRoot, 16 bytes.
layout(push_constant, std430) uniform Root {
    vec2 half_texel;
    uint slot;
    uint up;
} root;

layout(set = 0, binding = 0) uniform sampler samplers[4];
layout(set = 0, binding = 1) uniform texture2D textures[];

const uint LINEAR_CLAMP = 1u; // stein_gpu::Sampler::LinearClamp

layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 o_color;

vec4 tap(vec2 offset) {
    return textureLod(sampler2D(textures[root.slot], samplers[LINEAR_CLAMP]), v_uv + offset, 0.0);
}

void main() {
    vec2 h = root.half_texel;
    if (root.up == 0u) {
        vec4 sum = tap(vec2(0.0)) * 4.0;
        sum += tap(-h);
        sum += tap(h);
        sum += tap(vec2(h.x, -h.y));
        sum += tap(vec2(-h.x, h.y));
        o_color = sum / 8.0;
        return;
    }
    vec4 sum = tap(vec2(-h.x * 2.0, 0.0));
    sum += tap(vec2(-h.x, h.y)) * 2.0;
    sum += tap(vec2(0.0, h.y * 2.0));
    sum += tap(h) * 2.0;
    sum += tap(vec2(h.x * 2.0, 0.0));
    sum += tap(vec2(h.x, -h.y)) * 2.0;
    sum += tap(vec2(0.0, -h.y * 2.0));
    sum += tap(-h) * 2.0;
    o_color = sum / 12.0;
}
