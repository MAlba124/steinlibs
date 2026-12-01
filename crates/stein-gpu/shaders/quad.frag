#version 460
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_nonuniform_qualifier : require

// The 2D quad path, see stein_gpu::quad.

struct Quad {
    vec4 rect;
    vec4 clip;
    vec4 uv;
    uint color;
    uint slot;
    uint kind;
    uint radius;
};

layout(buffer_reference, std430, buffer_reference_align = 16) readonly buffer Quads {
    Quad q[];
};

layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Words {
    uint w[];
};

// The same block as the vertex stage.
layout(push_constant, std430) uniform Root {
    Quads quads;
    Words atlas;
    vec2 size;
    uvec2 atlas_size;
} root;

// The one global set. Samplers first, the unsized texture table must be
// the last binding.
layout(set = 0, binding = 0) uniform sampler samplers[4];
layout(set = 0, binding = 1) uniform texture2D textures[];

const uint NEAREST_CLAMP = 0u; // stein_gpu::Sampler::NearestClamp
const uint LINEAR_CLAMP = 1u; // stein_gpu::Sampler::LinearClamp
const uint SOLID = 0u;
const uint COVERAGE = 1u;
const uint IMAGE_LINEAR = 3u;
const uint FROST = 4u;
// How much a frosted quad lifts the colours behind it, 1 leaves them.
const float SATURATE = 1.5;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_color;
layout(location = 2) flat in uint v_slot;
layout(location = 3) flat in uint v_kind;
layout(location = 4) flat in ivec2 v_origin;
layout(location = 5) flat in vec4 v_rect;
layout(location = 6) flat in uvec2 v_shape;

layout(location = 0) out vec4 o_color;

// stein-shell round.rs, the same arithmetic in the same order. Coverage of
// the pixel centre against the rounded outline, less the hole for a ring.
float shape_coverage() {
    vec2 centre = (v_rect.xy + v_rect.zw) * 0.5;
    vec2 half_size = max(v_rect.zw - v_rect.xy, vec2(0.0)) * 0.5;
    float limit = min(half_size.x, half_size.y);
    vec2 d = gl_FragCoord.xy - centre;
    uint corner = d.x < 0.0 ? (d.y < 0.0 ? 0u : 3u) : (d.y < 0.0 ? 1u : 2u);
    float r = min(float((v_shape.x >> (corner * 8u)) & 0xffu), limit);
    float ax = abs(d.x) - half_size.x + r;
    float ay = abs(d.y) - half_size.y + r;
    float ox = max(ax, 0.0);
    float oy = max(ay, 0.0);
    float dist = sqrt(ox * ox + oy * oy) + min(max(ax, ay), 0.0) - r;
    float blur = float(v_shape.y >> 8u);
    if (blur > 0.0) {
        float fade = clamp(0.5 - dist / blur, 0.0, 1.0);
        return fade * fade * (3.0 - 2.0 * fade);
    }
    float outer = clamp(0.5 - dist, 0.0, 1.0);
    float stroke = float(v_shape.y & 0xffu);
    return stroke > 0.0 ? outer - clamp(0.5 - dist - stroke, 0.0, 1.0) : outer;
}

// round.rs alpha_byte, coverage times an alpha of 0 to 255 rounded to a byte.
float alpha_byte(float coverage, float alpha) {
    return floor(coverage * alpha + 0.5) / 255.0;
}

void main() {
    bool shaped = v_shape != uvec2(0u);
    if (v_kind == SOLID) {
        o_color = v_color;
        if (shaped) {
            o_color.a = alpha_byte(shape_coverage(), floor(v_color.a * 255.0 + 0.5));
        }
        return;
    }
    if (v_kind == COVERAGE) {
        // The atlas is plain bytes behind a pointer, read a word at a time.
        // The texel is the pixel minus the glyph's origin, no filtering.
        // Helper lanes of a 2x2 quad run this too, for pixels outside the
        // glyph, and still load, so the texel is clamped into the atlas.
        ivec2 last = max(ivec2(root.atlas_size) - 1, ivec2(0));
        ivec2 t = clamp(ivec2(gl_FragCoord.xy) - v_origin, ivec2(0), last);
        uint i = uint(t.y) * root.atlas_size.x + uint(t.x);
        uint word = root.atlas.w[i >> 2];
        float byte = float((word >> ((i & 3u) * 8u)) & 0xffu);
        // The colour's alpha, 0 and 255 both whole, scales the coverage as paint.rs rounds it
        float alpha = floor(v_color.a * 255.0 + 0.5);
        float cov = alpha >= 255.0 ? byte : floor((byte * alpha + 127.0) / 255.0);
        o_color = vec4(v_color.rgb, cov / 255.0);
        return;
    }
    if (v_kind == FROST) {
        // The blurred frame behind, at this pixel, saturated and tinted by
        // the colour as far as its alpha says.
        vec2 at = gl_FragCoord.xy / root.size;
        vec3 seen = textureLod(sampler2D(textures[nonuniformEXT(v_slot)], samplers[LINEAR_CLAMP]), at, 0.0).rgb;
        float grey = dot(seen, vec3(0.2126, 0.7152, 0.0722));
        seen = clamp(mix(vec3(grey), seen, SATURATE), 0.0, 1.0);
        float opacity = clamp(1.0 - v_uv.x, 0.0, 1.0);
        o_color = vec4(mix(seen, v_color.rgb, v_color.a), opacity);
        if (shaped) {
            o_color.a = alpha_byte(shape_coverage(), floor(opacity * 255.0 + 0.5));
        }
        return;
    }
    // Slots differ per quad, so the index is not uniform across a wave.
    // A branch per sampler keeps each sampler index constant.
    vec4 t;
    if (v_kind == IMAGE_LINEAR) {
        t = texture(sampler2D(textures[nonuniformEXT(v_slot)], samplers[LINEAR_CLAMP]), v_uv);
    } else {
        t = texture(sampler2D(textures[nonuniformEXT(v_slot)], samplers[NEAREST_CLAMP]), v_uv);
    }
    o_color = t * v_color;
    if (shaped) {
        o_color.a *= alpha_byte(shape_coverage(), 255.0);
    }
}
