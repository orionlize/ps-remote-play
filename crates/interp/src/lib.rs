// SPDX-License-Identifier: AGPL-3.0-only
//! Frame interpolation and extrapolation (tier T1 in docs/requirements.md
//! 6.6): hierarchical block-matching motion estimation plus motion-compensated
//! synthesis, in Vulkan compute shaders.
//!
//! Frames go in and out through host memory: so they can be scored against
//! ground truth, and because the client decodes in software, so its pictures
//! are there anyway. With hardware decoding the client should hand over
//! decoder images directly.

mod gpu;
mod t1;

pub use gpu::{Gpu, validation_errors};
pub use t1::{Params, SynthStats, T1, UploadStats};

/// An 8-bit 4:2:0 frame as three tightly packed planes (I420): Y, then U,
/// then V. Width and height are even.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32) -> Frame {
        assert!(width % 2 == 0 && height % 2 == 0, "4:2:0 needs even sizes");
        Frame {
            width,
            height,
            data: vec![0; Self::size(width, height)],
        }
    }

    /// Bytes in a frame of this size.
    pub fn size(width: u32, height: u32) -> usize {
        let luma = width as usize * height as usize;
        luma + luma / 2
    }

    fn luma_len(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn y(&self) -> &[u8] {
        &self.data[..self.luma_len()]
    }

    pub fn u(&self) -> &[u8] {
        let n = self.luma_len();
        &self.data[n..n + n / 4]
    }

    pub fn v(&self) -> &[u8] {
        let n = self.luma_len();
        &self.data[n + n / 4..]
    }

    pub fn y_mut(&mut self) -> &mut [u8] {
        let n = self.luma_len();
        &mut self.data[..n]
    }

    /// U and V planes.
    pub fn uv_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        let n = self.luma_len();
        self.data[n..].split_at_mut(n / 4)
    }

    /// Y, U and V.
    pub fn planes_mut(&mut self) -> [&mut [u8]; 3] {
        let n = self.luma_len();
        let (y, uv) = self.data.split_at_mut(n);
        let (u, v) = uv.split_at_mut(n / 4);
        [y, u, v]
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{})", self.width, self.height)
    }
}
