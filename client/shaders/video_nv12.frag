// SPDX-License-Identifier: AGPL-3.0-only
// NV12 (R8 luma + R8G8 interleaved chroma) to RGB. Used for zero-readback
// presentation of T1's GPU output and source slots on a shared Vulkan device.
#version 450

layout(set = 0, binding = 0) uniform sampler2D tex_y;
layout(set = 0, binding = 1) uniform sampler2D tex_uv;

layout(push_constant) uniform Push {
    mat4 yuv_to_rgb;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    vec2 c = texture(tex_uv, uv).rg;
    vec4 yuv = vec4(texture(tex_y, uv).r, c.x, c.y, 1.0);
    color = vec4(clamp((pc.yuv_to_rgb * yuv).rgb, 0.0, 1.0), 1.0);
}
