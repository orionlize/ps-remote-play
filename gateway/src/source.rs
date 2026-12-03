// SPDX-License-Identifier: AGPL-3.0-only
//! Where a console session's stream comes from: the console itself through
//! chiaki, or, for tests without one, a fake that makes up frames.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chiaki::Log;
use chiaki::controller::{Button, ControllerState};
use chiaki::regist::RegisteredHost;
use chiaki::session::{
    self, AudioHeader, Event, Handler, Session, SessionConfig, VideoProfile, VideoSample,
};
use gwproto::annexb;
use gwproto::api::{Codec, Profile};
use gwproto::wire::PadState;

/// What a source reports, on its own threads.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceEvent {
    /// The stream is up.
    Connected,
    /// Parameter sets.
    Header(Vec<u8>),
    Frame {
        data: Vec<u8>,
        ps5_index: u16,
        key: bool,
        recovered: bool,
    },
    AudioHeader(AudioHeader),
    Audio(Vec<u8>),
    Rumble(u8, u8),
    PinNeeded {
        incorrect: bool,
    },
    /// The session is over; why, if it wasn't asked to end.
    Quit(Option<String>),
}

pub type Sink = Box<dyn Fn(SourceEvent) + Send + Sync>;

pub trait Source: Send {
    fn set_input(&self, pad: PadState);
    fn request_keyframe(&self);
    /// The console's frame indices, `first..=last`.
    fn report_lost(&self, first: u16, last: u16);
    fn set_login_pin(&self, pin: &str);
}

pub fn video_profile(p: &Profile) -> VideoProfile {
    VideoProfile {
        width: p.width,
        height: p.height,
        max_fps: p.fps,
        bitrate_kbps: p.kbps,
        codec: match p.codec {
            Codec::H264 => session::Codec::H264,
            Codec::H265 => session::Codec::H265,
            Codec::H265Hdr => session::Codec::H265Hdr,
        },
    }
}

pub fn controller(pad: PadState) -> ControllerState {
    let mut state = ControllerState::idle();
    for (i, &b) in Button::ALL.iter().enumerate() {
        if pad.buttons & (1 << i) != 0 {
            state.set_button(b, true);
        }
    }
    state.set_triggers(pad.l2, pad.r2);
    state.set_sticks(pad.left, pad.right);
    state
}

/// The real console.
pub struct ChiakiSource {
    session: Session,
}

/// chiaki's buffer holds a few frames at most; a gateway on Wi-Fi gets them
/// in bunches.
const RECV_BUFFER: u32 = 2 << 20;

struct ChiakiSink {
    sink: Sink,
    codec: annexb::Codec,
}

impl Handler for ChiakiSink {
    fn event(&mut self, event: Event) {
        let e = match event {
            Event::Connected => SourceEvent::Connected,
            Event::LoginPinRequest { pin_incorrect } => SourceEvent::PinNeeded {
                incorrect: pin_incorrect,
            },
            Event::Rumble { left, right } => SourceEvent::Rumble(left, right),
            Event::Quit { reason, message } => {
                SourceEvent::Quit(reason.is_error().then(|| match message {
                    Some(m) if !m.is_empty() => format!("{reason} ({m})"),
                    _ => reason.to_string(),
                }))
            }
            Event::NicknameReceived(_) | Event::VideoFecFailure { .. } | Event::Other(_) => return,
        };
        (self.sink)(e);
    }

    fn video(&mut self, sample: VideoSample<'_>) -> bool {
        let nal = annexb::summarize(sample.data, self.codec);
        if nal.parameter_sets && !nal.vcl {
            (self.sink)(SourceEvent::Header(sample.data.to_vec()));
        } else {
            (self.sink)(SourceEvent::Frame {
                data: sample.data.to_vec(),
                ps5_index: sample.frame_index,
                key: nal.keyframe,
                recovered: sample.recovered,
            });
        }
        true
    }

    fn audio_header(&mut self, header: AudioHeader) {
        (self.sink)(SourceEvent::AudioHeader(header));
    }

    fn audio_frame(&mut self, opus: &[u8]) {
        (self.sink)(SourceEvent::Audio(opus.to_vec()));
    }
}

impl ChiakiSource {
    pub fn start(
        addr: &str,
        registration: &RegisteredHost,
        profile: &Profile,
        log: Arc<Log>,
        sink: Sink,
    ) -> Result<ChiakiSource> {
        let mut config = SessionConfig::new(addr, registration.clone(), video_profile(profile));
        config.recv_buffer = Some(RECV_BUFFER);
        let codec = if profile.codec == Codec::H264 {
            annexb::Codec::H264
        } else {
            annexb::Codec::Hevc
        };
        let mut session = Session::new(&config, log, Box::new(ChiakiSink { sink, codec }))
            .context("setting up the console session")?;
        session.start().context("starting the console session")?;
        Ok(ChiakiSource { session })
    }
}

impl Source for ChiakiSource {
    fn set_input(&self, pad: PadState) {
        if let Err(e) = self.session.set_controller_state(&controller(pad)) {
            log::warn!("sending input to the console: {e}");
        }
    }

    fn request_keyframe(&self) {
        if let Err(e) = self.session.request_idr() {
            log::warn!("asking the console for a keyframe: {e}");
        }
    }

    fn report_lost(&self, first: u16, last: u16) {
        if let Err(e) = self.session.report_lost_frames(first, last) {
            log::warn!("reporting lost frames to the console: {e}");
        }
    }

    fn set_login_pin(&self, pin: &str) {
        if let Err(e) = self.session.set_login_pin(pin) {
            log::warn!("sending the login PIN: {e}");
        }
    }
}

impl Drop for ChiakiSource {
    fn drop(&mut self) {
        // Let go of everything before saying goodbye.
        let _ = self.session.set_controller_state(&ControllerState::idle());
    }
}

/// Made-up frames at the profile's rate and bitrate, for testing the
/// gateway and its clients without a console. Frames carry HEVC NAL
/// headers, so keyframes are recognizable, and their index, so a test can
/// check what arrived; they don't decode.
pub struct FakeSource {
    state: Arc<FakeState>,
    thread: Option<JoinHandle<()>>,
}

struct FakeState {
    stop: AtomicBool,
    key: AtomicBool,
    input: Mutex<PadState>,
    lost: Mutex<Vec<(u16, u16)>>,
}

/// A PS5's HEVC parameter sets (1920x1080; from chiaki-ng's tests), so that
/// clients parse the fake stream's slice headers as they would a console's.
pub const FAKE_HEADER: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00,
    0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0x0a, 0xc0, 0x90, 0x00, 0x00, 0x00, 0x01,
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0xc2, 0xb9, 0x24, 0x29, 0x52, 0x70, 0x16,
    0xa0, 0x20, 0x20, 0x20, 0x80, 0x00, 0x07, 0xd2, 0x00, 0x01, 0xd4, 0xc0, 0x20, 0xe5, 0xa1, 0xe3,
    0xd0, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0xf3, 0xc0, 0x4c, 0x90,
];

/// The start of a PS5 IDR slice, and of a P slice that references the
/// frame before it (and could reference any of the eight before that).
const FAKE_SLICE_I: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xac, 0x25, 0xcf, 0x83, 0xff, 0x23, 0x54, 0xab, 0x5c, 0xf5,
];
const FAKE_SLICE_P: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xd2, 0x85, 0x7a, 0xaa, 0xa6, 0x08, 0x60, 0x13, 0x55, 0x17,
];

/// A frame of `len` bytes that reads like a console's (its slice header
/// does), with noise for the picture: it decodes to garbage, if at all.
pub fn fake_frame(index: u16, key: bool, len: usize) -> Vec<u8> {
    let mut f = if key { FAKE_SLICE_I } else { FAKE_SLICE_P }.to_vec();
    let mut x = u32::from(index).wrapping_mul(2_654_435_761) | 1;
    while f.len() < len {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        // No 00 00 0x inside the payload.
        f.push((x as u8) | 0x80);
    }
    f
}

impl FakeSource {
    pub fn start(profile: &Profile, sink: Sink) -> FakeSource {
        let state = Arc::new(FakeState {
            stop: AtomicBool::new(false),
            key: AtomicBool::new(true),
            input: Mutex::default(),
            lost: Mutex::default(),
        });
        let (fps, kbps) = (profile.fps.max(1), profile.kbps);
        let for_thread = state.clone();
        let thread = std::thread::Builder::new()
            .name("fake-console".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                sink(SourceEvent::Connected);
                sink(SourceEvent::Header(FAKE_HEADER.to_vec()));
                sink(SourceEvent::AudioHeader(AudioHeader {
                    channels: 2,
                    bits: 16,
                    rate: 48_000,
                    frame_size: 480,
                }));
                let frame_every = Duration::from_secs_f64(1.0 / f64::from(fps));
                let frame_bytes = (kbps as usize * 1000 / 8) / fps as usize;
                let start = Instant::now();
                let mut index: u16 = 1;
                let mut n: u64 = 0;
                let mut audio_n: u64 = 0;
                while !for_thread.stop.load(Ordering::Acquire) {
                    let key = for_thread.key.swap(false, Ordering::AcqRel);
                    // Frames vary a little; keyframes are much bigger.
                    let wobble = 0.7 + 0.6 * ((n * 7919 % 100) as f64 / 100.0);
                    let len = if key {
                        frame_bytes * 8
                    } else {
                        (frame_bytes as f64 * wobble) as usize
                    };
                    sink(SourceEvent::Frame {
                        data: fake_frame(index, key, len),
                        ps5_index: index,
                        key,
                        recovered: false,
                    });
                    index = index.wrapping_add(1);
                    n += 1;
                    // Audio: 10 ms Opus frames.
                    let due_audio = start.elapsed().as_millis() as u64 / 10;
                    while audio_n < due_audio {
                        sink(SourceEvent::Audio(vec![0xfc; 120]));
                        audio_n += 1;
                    }
                    let next = start + frame_every.mul_f64(n as f64);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
            })
            .expect("starting the fake console's thread");
        FakeSource {
            state,
            thread: Some(thread),
        }
    }
}

impl Source for FakeSource {
    fn set_input(&self, pad: PadState) {
        *self
            .state
            .input
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = pad;
    }

    fn request_keyframe(&self) {
        self.state.key.store(true, Ordering::Release);
    }

    fn report_lost(&self, first: u16, last: u16) {
        self.state
            .lost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((first, last));
    }

    fn set_login_pin(&self, _pin: &str) {}
}

impl Drop for FakeSource {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiaki::bitstream::{RefTracker, Verdict};

    #[test]
    fn fake_frames_read_as_hevc() {
        let key = fake_frame(7, true, 500);
        let s = annexb::summarize(&key, annexb::Codec::Hevc);
        assert!(s.vcl && s.keyframe && !s.parameter_sets);
        assert_eq!(key.len(), 500);
        let p = annexb::summarize(&fake_frame(8, false, 100), annexb::Codec::Hevc);
        assert!(p.vcl && !p.keyframe);
        let h = annexb::summarize(FAKE_HEADER, annexb::Codec::Hevc);
        assert!(h.parameter_sets && !h.vcl);
        // And as a console's to the slice-header parser: a lost frame
        // makes the next one reference an older one.
        let mut t = RefTracker::new(chiaki::session::Codec::H265, Arc::new(Log::new()));
        t.header(FAKE_HEADER);
        assert_eq!(
            t.check(&mut fake_frame(1, true, 3000), 1, true),
            Verdict::Decode
        );
        t.decoded(1);
        assert_eq!(
            t.check(&mut fake_frame(2, false, 3000), 2, false),
            Verdict::Decode
        );
        t.decoded(2);
        assert_eq!(
            t.check(&mut fake_frame(4, false, 3000), 4, false),
            Verdict::Rewritten { missing: 3, now: 2 }
        );
    }

    #[test]
    fn input_maps_to_buttons_in_order() {
        let pad = PadState {
            buttons: 1 | (1 << 15),
            ..PadState::IDLE
        };
        let state = controller(pad);
        assert!(state.is_pressed(Button::ALL[0]) && state.is_pressed(Button::ALL[15]));
        assert!(!state.is_pressed(Button::ALL[1]));
    }
}
