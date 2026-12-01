// SPDX-License-Identifier: AGPL-3.0-only
//! Just enough Annex B parsing to tell parameter sets from frames and
//! keyframes from the rest, for H.264 and HEVC.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    /// Guesses the codec from the first NAL unit of a codec header, which
    /// starts with an SPS (H.264) or a VPS (HEVC).
    pub fn sniff(data: &[u8]) -> Option<Codec> {
        let &first = nal_headers(data).next()?;
        if first & 0x1f == 7 {
            Some(Codec::H264)
        } else if (first >> 1) & 0x3f == 32 {
            Some(Codec::Hevc)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Has coded picture data.
    pub vcl: bool,
    /// Has an IDR picture (H.264) or an IRAP picture (HEVC: IDR, CRA, BLA).
    pub keyframe: bool,
    pub parameter_sets: bool,
}

pub fn summarize(data: &[u8], codec: Codec) -> Summary {
    let mut summary = Summary::default();
    for &header in nal_headers(data) {
        match codec {
            Codec::H264 => match header & 0x1f {
                1..=4 => summary.vcl = true,
                5 => (summary.vcl, summary.keyframe) = (true, true),
                7 | 8 => summary.parameter_sets = true,
                _ => {}
            },
            Codec::Hevc => match (header >> 1) & 0x3f {
                16..=23 => (summary.vcl, summary.keyframe) = (true, true),
                0..=31 => summary.vcl = true,
                32..=34 => summary.parameter_sets = true,
                _ => {}
            },
        }
    }
    summary
}

/// The first byte of each NAL unit (the byte after each `00 00 01`).
fn nal_headers(data: &[u8]) -> impl Iterator<Item = &u8> {
    data.windows(4)
        .filter(|w| w[..3] == [0, 0, 1])
        .map(|w| &w[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264() {
        let header = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x68, 0xee];
        assert_eq!(Codec::sniff(&header), Some(Codec::H264));
        let s = summarize(&header, Codec::H264);
        assert!(s.parameter_sets && !s.vcl);
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        assert_eq!(
            summarize(&idr, Codec::H264),
            Summary {
                vcl: true,
                keyframe: true,
                parameter_sets: false
            }
        );
        let p = [0, 0, 1, 0x41, 0x9a];
        assert_eq!(
            summarize(&p, Codec::H264),
            Summary {
                vcl: true,
                keyframe: false,
                parameter_sets: false
            }
        );
    }

    #[test]
    fn hevc() {
        let header = [
            0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01,
        ];
        assert_eq!(Codec::sniff(&header), Some(Codec::Hevc));
        assert!(summarize(&header, Codec::Hevc).parameter_sets);
        let idr = [0, 0, 0, 1, 0x26, 0x01, 0xaf]; // IDR_W_RADL
        assert!(summarize(&idr, Codec::Hevc).keyframe);
        let trail = [0, 0, 0, 1, 0x02, 0x01, 0xd0]; // TRAIL_R
        assert_eq!(
            summarize(&trail, Codec::Hevc),
            Summary {
                vcl: true,
                keyframe: false,
                parameter_sets: false
            }
        );
        assert_eq!(Codec::sniff(&trail), None);
    }
}
