// SPDX-License-Identifier: AGPL-3.0-only
//! Safe wrappers over csrc/native.c: the video decoder (FFmpeg), the audio
//! decoder (Opus), and SDL3's gamepad and audio output.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;

#[repr(C)]
struct RawPicture {
    planes: [*const u8; 3],
    strides: [c_int; 3],
    width: c_int,
    height: c_int,
    full_range: c_int,
    matrix: c_int,
}

#[repr(C)]
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct RawPad {
    /// Bit i is `chiaki::controller::Button::ALL[i]`.
    pub buttons: u32,
    pub l2: u8,
    pub r2: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

unsafe extern "C" {
    fn psn_decoder_open(hevc: c_int) -> *mut c_void;
    fn psn_decoder_close(d: *mut c_void);
    fn psn_decoder_decode(
        d: *mut c_void,
        data: *const u8,
        len: usize,
        out: *mut RawPicture,
    ) -> c_int;

    fn psn_opus_open(rate: c_int, channels: c_int) -> *mut c_void;
    fn psn_opus_decode(
        d: *mut c_void,
        data: *const u8,
        len: c_int,
        pcm: *mut i16,
        max_frame: c_int,
    ) -> c_int;
    fn psn_opus_close(d: *mut c_void);

    fn psn_sdl_init() -> c_int;
    fn psn_sdl_quit();
    fn psn_sdl_error() -> *const c_char;
    fn psn_pad_poll(
        timeout_ms: c_int,
        out: *mut RawPad,
        name: *mut c_char,
        name_len: usize,
    ) -> c_int;
    fn psn_pad_rumble(left: u8, right: u8);
    fn psn_audio_open(rate: c_int, channels: c_int) -> *mut c_void;
    fn psn_audio_put(s: *mut c_void, pcm: *const i16, bytes: c_int, max_queued: c_int) -> bool;
    fn psn_audio_close(s: *mut c_void);
}

/// Which colour matrix a picture uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// A decoded 4:2:0 picture, borrowed from the decoder until its next call.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    /// Y, U, V: (bytes, stride).
    pub planes: [(&'a [u8], usize); 3],
    pub full_range: bool,
    pub matrix: Matrix,
}

pub enum Decoded<'a> {
    Picture(Picture<'a>),
    /// Parameter sets, or a frame the decoder holds on to.
    Nothing,
}

#[derive(Debug)]
pub enum DecodeError {
    /// 10-bit (HDR) and other formats we don't show yet.
    Format,
    Ffmpeg(i32),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Format => f.write_str("unsupported pixel format"),
            DecodeError::Ffmpeg(e) => write!(f, "FFmpeg error {e}"),
        }
    }
}

pub struct Decoder(NonNull<c_void>);

// SAFETY: the decoder is only used through &mut, from one thread at a time.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(hevc: bool) -> Option<Decoder> {
        // SAFETY: plain constructor; null on failure.
        NonNull::new(unsafe { psn_decoder_open(hevc as c_int) }).map(Decoder)
    }

    pub fn decode(&mut self, sample: &[u8]) -> Result<Decoded<'_>, DecodeError> {
        let mut raw = RawPicture {
            planes: [std::ptr::null(); 3],
            strides: [0; 3],
            width: 0,
            height: 0,
            full_range: 0,
            matrix: 1,
        };
        // SAFETY: the decoder is live; sample is readable for its length; raw
        // is written only on success.
        let r =
            unsafe { psn_decoder_decode(self.0.as_ptr(), sample.as_ptr(), sample.len(), &mut raw) };
        match r {
            0 => Ok(Decoded::Nothing),
            1 if raw.width <= 0 || raw.height <= 0 => Ok(Decoded::Nothing),
            1 => {
                let (w, h) = (raw.width.max(0) as usize, raw.height.max(0) as usize);
                let rows = [h, h.div_ceil(2), h.div_ceil(2)];
                let widths = [w, w.div_ceil(2), w.div_ceil(2)];
                let planes = std::array::from_fn(|i| {
                    let stride = raw.strides[i].max(0) as usize;
                    // SAFETY: FFmpeg's frame holds `rows` lines of `stride`
                    // bytes per plane (the last line may be just `width`), and
                    // stays untouched until the next decode call, which needs
                    // &mut self.
                    let len = stride * (rows[i] - 1) + widths[i];
                    let bytes = unsafe { std::slice::from_raw_parts(raw.planes[i], len) };
                    (bytes, stride)
                });
                Ok(Decoded::Picture(Picture {
                    width: w as u32,
                    height: h as u32,
                    planes,
                    full_range: raw.full_range != 0,
                    matrix: match raw.matrix {
                        0 => Matrix::Bt601,
                        2 => Matrix::Bt2020,
                        _ => Matrix::Bt709,
                    },
                }))
            }
            -2 => Err(DecodeError::Format),
            e => Err(DecodeError::Ffmpeg(e)),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: opened in new, closed once.
        unsafe { psn_decoder_close(self.0.as_ptr()) }
    }
}

pub struct Opus {
    raw: NonNull<c_void>,
    channels: usize,
    pcm: Vec<i16>,
}

// SAFETY: used through &mut from one thread at a time.
unsafe impl Send for Opus {}

/// Opus frames are at most 120 ms; at 48 kHz that is 5760 samples.
const OPUS_MAX_FRAME: usize = 5760;

impl Opus {
    pub fn new(rate: u32, channels: u8) -> Option<Opus> {
        // SAFETY: plain constructor; null on failure.
        let raw = NonNull::new(unsafe { psn_opus_open(rate as c_int, c_int::from(channels)) })?;
        Some(Opus {
            raw,
            channels: channels.into(),
            pcm: vec![0; OPUS_MAX_FRAME * usize::from(channels)],
        })
    }

    /// Interleaved samples, or None if the packet is broken.
    pub fn decode(&mut self, packet: &[u8]) -> Option<&[i16]> {
        let len = c_int::try_from(packet.len()).ok()?;
        // SAFETY: pcm holds OPUS_MAX_FRAME samples per channel.
        let n = unsafe {
            psn_opus_decode(
                self.raw.as_ptr(),
                packet.as_ptr(),
                len,
                self.pcm.as_mut_ptr(),
                OPUS_MAX_FRAME as c_int,
            )
        };
        (n > 0).then(|| &self.pcm[..n as usize * self.channels])
    }
}

impl Drop for Opus {
    fn drop(&mut self) {
        // SAFETY: opened in new, closed once.
        unsafe { psn_opus_close(self.raw.as_ptr()) }
    }
}

/// SDL, for the lifetime of one stream, on the thread that made it. Only one
/// may exist at a time (the gamepad is a global in the C side).
pub struct Sdl {
    pub gamepad: bool,
    pub audio: bool,
}

impl Sdl {
    pub fn init() -> Sdl {
        // SAFETY: plain call; init failures are reported, not fatal.
        let ok = unsafe { psn_sdl_init() };
        let sdl = Sdl {
            gamepad: ok & 1 != 0,
            audio: ok & 2 != 0,
        };
        if !sdl.gamepad || !sdl.audio {
            log::warn!(
                "SDL: gamepad {}, audio {}: {}",
                sdl.gamepad,
                sdl.audio,
                sdl_error()
            );
        }
        sdl
    }

    /// Waits up to `timeout_ms` for input and reads the first gamepad.
    pub fn poll(&self, timeout_ms: i32) -> Option<(RawPad, String)> {
        if !self.gamepad {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.max(0) as u64));
            return None;
        }
        let mut pad = RawPad::default();
        let mut name = [0 as c_char; 128];
        // SAFETY: pad and name are writable; name's length is passed.
        let open = unsafe { psn_pad_poll(timeout_ms, &mut pad, name.as_mut_ptr(), name.len()) };
        (open != 0).then(|| {
            // SAFETY: the C side always NUL-terminates within the buffer.
            let name = unsafe { CStr::from_ptr(name.as_ptr()) };
            (pad, name.to_string_lossy().into_owned())
        })
    }

    pub fn rumble(&self, left: u8, right: u8) {
        if self.gamepad {
            // SAFETY: plain call on this thread.
            unsafe { psn_pad_rumble(left, right) }
        }
    }

    pub fn open_audio(&self, rate: u32, channels: u8) -> Option<AudioOut> {
        if !self.audio {
            return None;
        }
        // SAFETY: plain constructor; null on failure.
        let raw = NonNull::new(unsafe { psn_audio_open(rate as c_int, c_int::from(channels)) });
        if raw.is_none() {
            log::warn!("SDL audio: {}", sdl_error());
        }
        Some(AudioOut {
            raw: raw?,
            // 100 ms of samples.
            max_queued: (rate as usize * usize::from(channels) * 2 / 10) as c_int,
        })
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        // SAFETY: on the thread that initialised SDL.
        unsafe { psn_sdl_quit() }
    }
}

fn sdl_error() -> String {
    // SAFETY: SDL returns a valid, possibly empty, string.
    unsafe { CStr::from_ptr(psn_sdl_error()) }
        .to_string_lossy()
        .into_owned()
}

/// An SDL audio stream on the default speakers. SDL's streams lock
/// themselves, so samples can be put from chiaki's thread.
pub struct AudioOut {
    raw: NonNull<c_void>,
    max_queued: c_int,
}

// SAFETY: SDL audio streams are internally locked.
unsafe impl Send for AudioOut {}

impl AudioOut {
    pub fn put(&self, pcm: &[i16]) {
        let Ok(bytes) = c_int::try_from(std::mem::size_of_val(pcm)) else {
            return;
        };
        // SAFETY: the stream is open; pcm is readable for `bytes`.
        unsafe { psn_audio_put(self.raw.as_ptr(), pcm.as_ptr(), bytes, self.max_queued) };
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        // SAFETY: opened in open_audio, closed once, before SDL quits (the
        // owner drops it first).
        unsafe { psn_audio_close(self.raw.as_ptr()) }
    }
}
