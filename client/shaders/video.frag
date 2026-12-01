// SPDX-License-Identifier: AGPL-3.0-only
// YUV 4:2:0 planes to RGB. The matrix carries the range expansion and the
// colour matrix (BT.601 / 709 / 2020), worked out on the CPU per stream.
#version 450

layout(set = 0, binding = 0) uniform sampler2D tex_y;
layout(set = 0, binding = 1) uniform sampler2D tex_u;
layout(set = 0, binding = 2) uniform sampler2D tex_v;

layout(push_constant) uniform Push {
    mat4 yuv_to_rgb;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    vec4 yuv = vec4(texture(tex_y, uv).r, texture(tex_u, uv).r, texture(tex_v, uv).r, 1.0);
    color = vec4(clamp((pc.yuv_to_rgb * yuv).rgb, 0.0, 1.0), 1.0);
}
