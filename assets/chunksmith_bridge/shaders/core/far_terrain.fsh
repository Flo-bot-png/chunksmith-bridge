#version 330
// Chunksmith Bridge: far terrain. Hidden where the world draws its own chunks (the footprint
// mask, one bit a chunk column), fogged like the world. Textured by its material (the colour's
// alpha byte, mesh.rs): a pixel grain of 16 a block, a shade per block and broad patches, each
// fading out once it is smaller than a screen pixel, so the land never shimmers.
#include <minecraft:fog.glsl>

layout(std140) uniform FarData {
    // xyz: the camera, relative to the mask's corner; w: daylight (1 by day).
    vec4 CameraLocal;
    // x: the mask's width in chunks; y: 1 when the mask is in use; z: how far the far terrain
    // reaches, in blocks; w: 1 when the world's fog is kept.
    ivec4 MaskInfo;
    uvec4 Mask[131]; // far.rs MASK_VECS
};

in vec4 vertexColor;
in vec3 relative;

out vec4 fragColor;

float fog_ramp(float d, float start, float end) {
    if (d <= start) {
        return 0.0;
    }
    if (d >= end) {
        return 1.0;
    }
    return (d - start) / (end - start);
}

float hash(vec2 p) {
    vec3 q = fract(vec3(p.xyx) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

float value_noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u = f * f * (3.0 - 2.0 * f);
    return mix(mix(hash(i), hash(i + vec2(1.0, 0.0)), u.x),
               mix(hash(i + vec2(0.0, 1.0)), hash(i + vec2(1.0, 1.0)), u.x), u.y);
}

// Grain, block shade and patch strength of each material: rough (stone, dirt, wood...), grass,
// leaves, water, smooth (sand, snow, ice).
vec3 strength(int mat) {
    if (mat == 1) return vec3(0.14, 0.06, 0.14);
    if (mat == 2) return vec3(0.30, 0.10, 0.12);
    if (mat == 3) return vec3(0.04, 0.02, 0.07);
    if (mat == 4) return vec3(0.07, 0.03, 0.05);
    return vec3(0.18, 0.08, 0.10);
}

vec3 textured(vec3 color, vec3 local) {
    int mat = int(vertexColor.a * 255.0 + 0.5);
    vec3 n = normalize(cross(dFdx(local), dFdy(local)));
    bool top = abs(n.y) > 0.5;
    // The face's own two axes; a nudge into the block keeps faces on a block edge in their block.
    vec2 uv = top ? local.xz : (abs(n.x) > 0.5 ? local.zy : local.xy);
    uv += 0.001;
    float face = top ? 0.0 : (abs(n.x) > 0.5 ? 31.0 : 57.0);
    // How many blocks one screen pixel covers.
    vec2 fw = fwidth(uv);
    float per_pixel = max(fw.x, fw.y);
    float grain_fade = clamp(1.5 - per_pixel * 16.0, 0.0, 1.0);
    float block_fade = clamp(1.5 - per_pixel, 0.0, 1.0);
    vec3 k = strength(mat);
    float grain = hash(floor(uv * 16.0) + face) - 0.5;
    float block = hash(floor(uv) * 1.37 + face + 7.0) - 0.5;
    float patches = value_noise(uv / 24.0) + 0.5 * value_noise(uv / 7.0) - 0.75;
    float f = 1.0 + grain * k.x * grain_fade * 2.0 + block * k.y * block_fade * 2.0 + patches * k.z;
    if (mat == 2) {
        // Leaves: dark gaps between them.
        f *= mix(1.0, step(0.18, hash(floor(uv * 16.0) + 3.0)) * 0.45 + 0.55, grain_fade);
    }
    if (mat == 1 && !top) {
        // A grass cliff shows mostly dirt, as bright as its shaded grass.
        vec3 dirt = vec3(0.53, 0.38, 0.26) * (dot(color, vec3(1.0 / 3.0)) / 0.47);
        color = mix(color, dirt, 0.6);
    }
    return color * f;
}

void main() {
    if (MaskInfo.y != 0) {
        vec3 local = relative + CameraLocal.xyz;
        ivec2 c = ivec2(floor(local.xz / 16.0));
        int n = MaskInfo.x;
        if (c.x >= 0 && c.y >= 0 && c.x < n && c.y < n) {
            int bit = c.y * n + c.x;
            uvec4 v = Mask[bit >> 7];
            int lane = (bit >> 5) & 3;
            uint word = lane == 0 ? v.x : (lane == 1 ? v.y : (lane == 2 ? v.z : v.w));
            if (((word >> uint(bit & 31)) & 1u) != 0u) {
                discard;
            }
        }
    }
    float spherical = length(relative);
    float cylindrical = max(length(relative.xz), abs(relative.y));
    float fog = max(
        fog_ramp(spherical, FogEnvironmentalStart, FogEnvironmentalEnd),
        fog_ramp(cylindrical, FogRenderDistanceStart, FogRenderDistanceEnd)
    );
    // Its last tenth fades into the sky, so it never ends in a hard edge.
    float reach = float(MaskInfo.z);
    fog = max(fog, fog_ramp(length(relative.xz), reach * 0.9, reach));
    vec3 local = relative + CameraLocal.xyz;
    vec3 color = textured(vertexColor.rgb, local) * CameraLocal.w;
    fragColor = vec4(mix(color, FogColor.rgb, fog * FogColor.a), 1.0);
}
