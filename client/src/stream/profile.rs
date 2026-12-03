// SPDX-License-Identifier: AGPL-3.0-only
//! Which stream profile to ask the console for (FR-AV-01, FR-AV-05): what
//! the settings say, and for "auto" what the way to the console can carry.

use chiaki::session::{Codec, VideoProfile};

/// How packets reach the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Lan,
    /// Tailscale, peer to peer.
    TsDirect,
    /// Tailscale through one of our own devices, over UDP.
    TsPeerRelay,
    /// Tailscale through a DERP server, over TCP: the worst of the three.
    TsDerp,
    /// Tailscale, and `tailscale status` couldn't say how.
    Tailscale,
    /// Some other VPN or tunnel.
    Tunnel,
}

impl Path {
    pub fn label(self) -> &'static str {
        match self {
            Path::Lan => "局域网直连",
            Path::TsDirect => "Tailscale 直连",
            Path::TsPeerRelay => "Tailscale Peer Relay",
            Path::TsDerp => "Tailscale DERP 中继",
            Path::Tailscale => "Tailscale",
            Path::Tunnel => "VPN 隧道",
        }
    }

    /// For "auto": the resolution, and the most bitrate the way carries well.
    /// Over DERP, the stream rides a TCP connection through someone's server
    /// and stalls on every loss, so it gets the conservative profile; so does
    /// a Tailscale way we can't tell.
    fn auto(self) -> (u32, Option<u32>) {
        match self {
            Path::Lan => (1080, None),
            Path::TsDirect | Path::TsPeerRelay | Path::Tunnel => (1080, Some(10_000)),
            Path::TsDerp | Path::Tailscale => (720, Some(6_000)),
        }
    }
}

/// What the settings ask for; None is "auto".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    /// Vertical resolution: 1080, 720, 540 or 360.
    pub lines: Option<u32>,
    pub kbps: Option<u32>,
    /// 30 or 60.
    pub fps: u32,
    pub codec: Option<Codec>,
}

impl Default for Quality {
    fn default() -> Self {
        Quality {
            lines: None,
            kbps: None,
            fps: 60,
            codec: None,
        }
    }
}

/// The profile to ask for. An auto bitrate is chiaki's preset for the
/// resolution, capped by what the way carries.
pub fn pick(path: Path, q: Quality) -> VideoProfile {
    let (auto_lines, cap) = path.auto();
    let fps = if q.fps <= 30 { 30 } else { 60 };
    let codec = q.codec.unwrap_or(Codec::H265);
    let mut profile = VideoProfile::preset(q.lines.unwrap_or(auto_lines), fps, codec)
        .or_else(|| VideoProfile::preset(auto_lines, fps, codec))
        .expect("chiaki has presets for 360p to 1080p at 30 and 60 fps");
    profile.bitrate_kbps = match (q.kbps, cap) {
        (Some(kbps), _) => kbps,
        (None, Some(cap)) => profile.bitrate_kbps.min(cap),
        (None, None) => profile.bitrate_kbps,
    };
    profile
}

/// "720p · 60 帧 · 6 Mbps · HEVC".
pub fn describe(p: &VideoProfile) -> String {
    let mbps = p.bitrate_kbps as f32 / 1000.0;
    let mbps = if p.bitrate_kbps.is_multiple_of(1000) {
        format!("{mbps:.0}")
    } else {
        format!("{mbps:.1}")
    };
    let codec = if p.codec.is_hevc() { "HEVC" } else { "H.264" };
    format!("{}p · {} 帧 · {mbps} Mbps · {codec}", p.height, p.max_fps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto(path: Path) -> String {
        describe(&pick(path, Quality::default()))
    }

    #[test]
    fn auto_follows_the_way_to_the_console() {
        assert_eq!(auto(Path::Lan), "1080p · 60 帧 · 15 Mbps · HEVC");
        assert_eq!(auto(Path::TsDirect), "1080p · 60 帧 · 10 Mbps · HEVC");
        assert_eq!(auto(Path::TsPeerRelay), "1080p · 60 帧 · 10 Mbps · HEVC");
        assert_eq!(auto(Path::Tunnel), "1080p · 60 帧 · 10 Mbps · HEVC");
        assert_eq!(auto(Path::TsDerp), "720p · 60 帧 · 6 Mbps · HEVC");
        assert_eq!(auto(Path::Tailscale), "720p · 60 帧 · 6 Mbps · HEVC");
    }

    #[test]
    fn settings_win_over_auto() {
        let q = |lines, kbps, fps, codec| Quality {
            lines,
            kbps,
            fps,
            codec,
        };
        // A resolution alone: its preset bitrate, still capped by the way.
        let p = pick(Path::TsDerp, q(Some(1080), None, 60, None));
        assert_eq!(describe(&p), "1080p · 60 帧 · 6 Mbps · HEVC");
        let p = pick(Path::Lan, q(Some(720), None, 60, None));
        assert_eq!(describe(&p), "720p · 60 帧 · 10 Mbps · HEVC");
        // A bitrate is taken as asked, even over DERP.
        let p = pick(Path::TsDerp, q(None, Some(20_000), 30, Some(Codec::H264)));
        assert_eq!(describe(&p), "720p · 30 帧 · 20 Mbps · H.264");
        assert_eq!((p.width, p.height), (1280, 720));
    }

    #[test]
    fn odd_bitrates_keep_a_decimal() {
        let p = pick(
            Path::Lan,
            Quality {
                kbps: Some(7_500),
                ..Quality::default()
            },
        );
        assert_eq!(describe(&p), "1080p · 60 帧 · 7.5 Mbps · HEVC");
    }
}
