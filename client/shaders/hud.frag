// SPDX-License-Identifier: AGPL-3.0-only
// The HUD's premultiplied bitmap, from the top-left part of its texture
// (the texture only grows, so it may be bigger than the bitmap).
#version 450

layout(set = 0, binding = 0) uniform sampler2D tex;

layout(push_constant) uniform Push {
    vec2 used;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    color = texture(tex, uv * pc.used);
}
