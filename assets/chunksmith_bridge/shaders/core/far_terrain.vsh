#version 330
// Chunksmith Bridge: far terrain. Vertices are relative to their region's corner; Offset moves
// them to the camera. The world's projection ends at its far plane, so depth is the world's up to
// half that distance and falls off as 1/distance beyond it: the far terrain sorts behind the
// world's own chunks and is never clipped.
#include <minecraft:dynamictransforms.glsl>
#include <minecraft:projection.glsl>

layout(push_constant) uniform Push {
    vec4 Offset;
};

in vec3 Position;
in vec4 Color;

out vec4 vertexColor;
out vec3 relative;

void main() {
    vec3 rel = Position + Offset.xyz;
    vec4 clip = ProjMat * ModelViewMat * vec4(rel, 1.0);
    float w = max(clip.w, 0.0001);
    float a = ProjMat[2][2];
    float b = ProjMat[3][2];
    float depth = max(b / w - a, 0.5 * b / w);
    clip.z = depth * clip.w;
    gl_Position = clip;
    vertexColor = Color;
    relative = rel;
}
