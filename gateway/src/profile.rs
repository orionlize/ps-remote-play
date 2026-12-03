// SPDX-License-Identifier: AGPL-3.0-only
//! Which profile to ask the console for (FR-AV-05): what the client asked,
//! and for "auto" what the probe measured between the gateway and it. Also
//! the step down when the way can't keep up (FR-NET-04).

use chiaki::session::{self, VideoProfile};
use gwproto::api::{Codec, PathHint, Profile, ProfileRequest};

/// Share of the measured bandwidth the stream may use: the rest is room for
/// parity, repairs, audio and the measurement's error.
const HEADROOM: f64 = 0.7;

fn preset(lines: u32, fps: u32, codec: Codec) -> Option<Profile> {
    let c = match codec {
        Codec::H264 => session::Codec::H264,
        Codec::H265 => session::Codec::H265,
        Codec::H265Hdr => session::Codec::H265Hdr,
    };
    VideoProfile::preset(lines, fps, c).map(|p| Profile {
        width: p.width,
        height: p.height,
        fps: p.max_fps,
        kbps: p.bitrate_kbps,
        codec,
    })
}

/// The profile for a request. `measured_kbps` is the probe's result, if it
/// ran and got through; without it, the client's path decides.
pub fn choose(req: &ProfileRequest, measured_kbps: Option<u32>, path: Option<PathHint>) -> Profile {
    let fps = if req.fps.is_some_and(|f| f <= 30) {
        30
    } else {
        60
    };
    let codec = req.codec.unwrap_or(Codec::H265);
    // What the way carries, kbit/s; None for "plenty" (at home).
    let usable = match (measured_kbps, path) {
        (Some(m), _) if m > 0 => Some((f64::from(m) * HEADROOM) as u32),
        (_, Some(PathHint::Lan)) => None,
        (_, Some(PathHint::Direct | PathHint::PeerRelay | PathHint::Tunnel)) => Some(10_000),
        _ => Some(6_000),
    };
    // DERP rides TCP: repairs and parity can't help, so stay modest.
    let usable = match path {
        Some(PathHint::Derp) => Some(usable.unwrap_or(6_000).min(6_000)),
        _ => usable,
    };
    let lines = req.lines.unwrap_or(match usable {
        None => 1080,
        Some(u) if u >= 8_000 => 1080,
        Some(u) if u >= 4_000 => 720,
        Some(u) if u >= 2_000 => 540,
        Some(_) => 360,
    });
    let mut p = preset(lines, fps, codec)
        .or_else(|| preset(1080, fps, codec))
        .expect("chiaki has presets for 360p to 1080p");
    p.kbps = match (req.kbps, usable) {
        (Some(k), _) => k,
        (None, Some(u)) => p.kbps.min(u.max(1_000)),
        (None, None) => p.kbps,
    };
    p
}

/// One step down: the bitrate first, then the resolution.
pub fn lower(p: &Profile) -> Option<Profile> {
    let steps: [(u32, u32); 6] = [
        (1080, 15_000),
        (1080, 10_000),
        (720, 6_000),
        (720, 4_000),
        (540, 2_500),
        (360, 1_200),
    ];
    let next = steps
        .iter()
        .find(|&&(lines, kbps)| lines < p.height || (lines == p.height && kbps < p.kbps))?;
    let mut q = preset(next.0, p.fps, p.codec)?;
    q.kbps = next.1;
    Some(q)
}

pub fn describe(p: &Profile) -> String {
    format!(
        "{}x{}@{} {:?} {} kbit/s",
        p.width, p.height, p.fps, p.codec, p.kbps
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto(measured: Option<u32>, path: Option<PathHint>) -> (u32, u32) {
        let p = choose(&ProfileRequest::default(), measured, path);
        (p.height, p.kbps)
    }

    #[test]
    fn auto_follows_the_measurement() {
        assert_eq!(auto(Some(40_000), None), (1080, 15_000));
        assert_eq!(auto(Some(15_000), None), (1080, 10_500));
        assert_eq!(auto(Some(9_000), None), (720, 6_300));
        assert_eq!(auto(Some(4_000), None), (540, 2_800));
        assert_eq!(auto(Some(1_000), None), (360, 1_000));
    }

    #[test]
    fn without_a_measurement_the_path_decides() {
        assert_eq!(auto(None, Some(PathHint::Lan)), (1080, 15_000));
        assert_eq!(auto(None, Some(PathHint::Direct)), (1080, 10_000));
        assert_eq!(auto(None, Some(PathHint::Derp)), (720, 6_000));
        assert_eq!(auto(None, None), (720, 6_000));
        // DERP stays modest whatever the probe says.
        assert_eq!(auto(Some(40_000), Some(PathHint::Derp)), (720, 6_000));
    }

    #[test]
    fn what_the_client_asks_wins() {
        let req = ProfileRequest {
            lines: Some(720),
            fps: Some(30),
            kbps: Some(8_000),
            codec: Some(Codec::H264),
        };
        let p = choose(&req, Some(2_000), Some(PathHint::Derp));
        assert_eq!(
            (p.width, p.height, p.fps, p.kbps, p.codec),
            (1280, 720, 30, 8_000, Codec::H264)
        );
    }

    #[test]
    fn stepping_down() {
        let mut p = choose(&ProfileRequest::default(), None, Some(PathHint::Lan));
        let mut seen = vec![(p.height, p.kbps)];
        while let Some(q) = lower(&p) {
            p = q;
            seen.push((p.height, p.kbps));
        }
        assert_eq!(
            seen,
            vec![
                (1080, 15_000),
                (1080, 10_000),
                (720, 6_000),
                (720, 4_000),
                (540, 2_500),
                (360, 1_200)
            ]
        );
        // From an odd profile, the next step below it.
        let odd = Profile {
            kbps: 8_000,
            ..choose(&ProfileRequest::default(), None, Some(PathHint::Lan))
        };
        assert_eq!(lower(&odd).map(|p| (p.height, p.kbps)), Some((720, 6_000)));
    }
}
