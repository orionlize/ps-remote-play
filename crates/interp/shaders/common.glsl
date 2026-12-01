// SPDX-License-Identifier: AGPL-3.0-only
// Definitions shared by the T1 shaders.

#ifndef T1_COMMON_GLSL
#define T1_COMMON_GLSL

// Motion-estimation block size, in pixels of the level being searched.
#define BLOCK 8

// One motion-field entry. `v` is the motion over one source frame interval
// (frame A to frame B) in full-resolution pixels. `cost` is the mean absolute
// luma difference along the chosen trajectory, and `texture` the mean
// absolute luma gradient of B over the block (at the level searched), both
// in 8-bit units: a zero vector on a flat block says little.
struct Block {
    vec2 v;
    float cost;
    float texture;
};

// Scene-change verdict: written by cut.comp, read by synth.comp and the host.
struct Verdict {
    uint cut;
    float mean_cost;
    float bad_fraction;
    float hist_change;
};

#endif
