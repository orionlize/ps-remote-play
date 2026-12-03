// SPDX-License-Identifier: AGPL-3.0-only
//! Remote Play session: logs in with a registered host's keys, then delivers
//! video (Annex B H.264 / HEVC), audio (Opus) and events, and sends
//! controller input.

use std::ffi::{CStr, CString, c_char, c_void};
use std::fmt;
use std::mem::MaybeUninit;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, PoisonError};

use crate::controller::ControllerState;
use crate::regist::{RegisteredHost, c_chars_to_string};
use crate::{Error, Log, Result, sys};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    H265,
    H265Hdr,
}

impl Codec {
    pub(crate) fn raw(self) -> sys::ChiakiCodec {
        match self {
            Codec::H264 => sys::CHIAKI_CODEC_H264,
            Codec::H265 => sys::CHIAKI_CODEC_H265,
            Codec::H265Hdr => sys::CHIAKI_CODEC_H265_HDR,
        }
    }

    pub fn is_hevc(self) -> bool {
        self != Codec::H264
    }
}

/// What to ask the console for. It may answer with less (see
/// [`SessionConfig::auto_downgrade`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
}

impl VideoProfile {
    /// chiaki-ng's preset for `lines` (360, 540, 720 or 1080) at `fps` (30 or
    /// 60), with its default bitrate for that resolution.
    pub fn preset(lines: u32, fps: u32, codec: Codec) -> Option<Self> {
        let resolution = match lines {
            360 => sys::CHIAKI_VIDEO_RESOLUTION_PRESET_360p,
            540 => sys::CHIAKI_VIDEO_RESOLUTION_PRESET_540p,
            720 => sys::CHIAKI_VIDEO_RESOLUTION_PRESET_720p,
            1080 => sys::CHIAKI_VIDEO_RESOLUTION_PRESET_1080p,
            _ => return None,
        };
        let fps = match fps {
            30 => sys::CHIAKI_VIDEO_FPS_PRESET_30,
            60 => sys::CHIAKI_VIDEO_FPS_PRESET_60,
            _ => return None,
        };
        let mut raw = sys::ChiakiConnectVideoProfile::default();
        // SAFETY: raw is valid and writable; the arguments are valid presets.
        unsafe { sys::chiaki_connect_video_profile_preset(&mut raw, resolution, fps) };
        Some(VideoProfile {
            width: raw.width,
            height: raw.height,
            max_fps: raw.max_fps,
            bitrate_kbps: raw.bitrate,
            codec,
        })
    }

    fn raw(&self) -> sys::ChiakiConnectVideoProfile {
        sys::ChiakiConnectVideoProfile {
            width: self.width,
            height: self.height,
            max_fps: self.max_fps,
            bitrate: self.bitrate_kbps,
            codec: self.codec.raw(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Console address (IPv4 literal or hostname).
    pub host: String,
    pub registration: RegisteredHost,
    pub video: VideoProfile,
    /// Let the console fall back to a lower profile than asked for.
    pub auto_downgrade: bool,
    pub enable_dualsense: bool,
    /// Have chiaki ask for an IDR frame whenever FEC cannot rebuild a frame,
    /// and drop P-frames until it arrives.
    pub idr_on_fec_failure: bool,
    /// Upper bound (0..1) on the packet loss reported back to the console,
    /// which otherwise lowers the bitrate on its own.
    pub packet_loss_max: f64,
    /// The largest IP packet the path carries, if known (a tunnel's interface
    /// MTU). Senkusha then skips its MTU search, which is slow over a
    /// tunnel and guesses low; None lets it search (chiaki-sys patches
    /// senkusha.c for this).
    pub mtu: Option<u32>,
    /// SO_RCVBUF for the stream's socket, in bytes, set once it is
    /// connected. chiaki's own is 100 KiB, a few frames at most; Linux caps
    /// the request at `net.core.rmem_max`.
    pub recv_buffer: Option<u32>,
}

impl SessionConfig {
    /// chiaki-ng's defaults: auto downgrade on, IDR on FEC failure off, at
    /// most 5 % loss reported, MTU searched, chiaki's receive buffer.
    pub fn new(host: impl Into<String>, registration: RegisteredHost, video: VideoProfile) -> Self {
        SessionConfig {
            host: host.into(),
            registration,
            video,
            auto_downgrade: true,
            enable_dualsense: false,
            idr_on_fec_failure: false,
            packet_loss_max: 0.05,
            mtu: None,
            recv_buffer: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QuitReason(pub sys::ChiakiQuitReason);

impl QuitReason {
    /// False for a stop we asked for and for the console shutting the
    /// stream down normally (same test as chiaki's
    /// `chiaki_quit_reason_is_error`).
    pub fn is_error(self) -> bool {
        self.0 != sys::CHIAKI_QUIT_REASON_STOPPED
            && self.0 != sys::CHIAKI_QUIT_REASON_STREAM_CONNECTION_REMOTE_SHUTDOWN
    }

    pub fn message(self) -> &'static str {
        // SAFETY: returns a static string for any value.
        unsafe { CStr::from_ptr(sys::chiaki_quit_reason_string(self.0)) }
            .to_str()
            .unwrap_or("(invalid quit reason)")
    }
}

impl fmt::Display for QuitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The stream is up; input can be sent from here on.
    Connected,
    /// The console wants the PSN login PIN (if one is set); answer with
    /// [`Session::set_login_pin`].
    LoginPinRequest {
        pin_incorrect: bool,
    },
    NicknameReceived(String),
    Rumble {
        left: u8,
        right: u8,
    },
    /// FEC could not rebuild a frame. Only sent when
    /// [`SessionConfig::idr_on_fec_failure`] is on.
    VideoFecFailure {
        frame_index: i32,
        idr_request_sent: bool,
    },
    /// Last event of a session.
    Quit {
        reason: QuitReason,
        message: Option<String>,
    },
    /// Anything else, by `ChiakiEventType`.
    Other(sys::ChiakiEventType),
}

impl Event {
    /// # Safety
    /// `raw` must be a valid event from chiaki; the union member read is the
    /// one its type says is set.
    unsafe fn from_raw(raw: &sys::ChiakiEvent) -> Self {
        // SAFETY: each arm reads the union member that chiaki sets for that
        // event type (see session.h).
        unsafe {
            let data = &raw.__bindgen_anon_1;
            match raw.type_ {
                sys::CHIAKI_EVENT_CONNECTED => Event::Connected,
                sys::CHIAKI_EVENT_LOGIN_PIN_REQUEST => Event::LoginPinRequest {
                    pin_incorrect: data.login_pin_request.pin_incorrect,
                },
                sys::CHIAKI_EVENT_NICKNAME_RECEIVED => {
                    Event::NicknameReceived(c_chars_to_string(&data.server_nickname))
                }
                sys::CHIAKI_EVENT_RUMBLE => Event::Rumble {
                    left: data.rumble.left,
                    right: data.rumble.right,
                },
                sys::CHIAKI_EVENT_VIDEO_FEC_FAILURE => Event::VideoFecFailure {
                    frame_index: data.video_fec_failure.frame_index,
                    idr_request_sent: data.video_fec_failure.idr_request_sent,
                },
                sys::CHIAKI_EVENT_QUIT => {
                    let quit = data.quit;
                    let message = (!quit.reason_str.is_null()).then(|| {
                        CStr::from_ptr(quit.reason_str)
                            .to_string_lossy()
                            .into_owned()
                    });
                    Event::Quit {
                        reason: QuitReason(quit.reason),
                        message,
                    }
                }
                other => Event::Other(other),
            }
        }
    }
}

/// One `video_sample_cb` call: the codec header (parameter sets) when the
/// console switches stream profile, otherwise one complete frame. Annex B.
#[derive(Debug, Clone, Copy)]
pub struct VideoSample<'a> {
    pub data: &'a [u8],
    /// The console's frame counter (wraps at 2^16; lost frames take numbers
    /// too). Not meaningful for a header.
    pub frame_index: u16,
    /// Frames lost just before this one.
    pub frames_lost: i32,
    /// This frame was rebuilt with FEC.
    pub recovered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub channels: u8,
    pub bits: u8,
    pub rate: u32,
    /// Samples per channel in one frame.
    pub frame_size: u32,
}

/// Receives what a session produces. Methods are called on chiaki's threads
/// (session thread, Takion receive thread), never two at once; keep them
/// short, since the receive path waits for them.
pub trait Handler: Send {
    fn event(&mut self, event: Event);

    /// Return false if the sample cannot be used; chiaki then reports the
    /// frame as corrupt, and the console answers with a fresh keyframe.
    fn video(&mut self, sample: VideoSample<'_>) -> bool {
        let _ = sample;
        true
    }

    fn audio_header(&mut self, header: AudioHeader) {
        let _ = header;
    }

    /// One Opus packet.
    fn audio_frame(&mut self, opus: &[u8]) {
        let _ = opus;
    }
}

/// What chiaki's callbacks get as their user pointer.
struct HandlerCell {
    handler: Mutex<Box<dyn Handler>>,
    /// The session, for the callbacks to look into its state.
    session: NonNull<sys::ChiakiSession>,
    recv_buffer: Option<u32>,
}

/// A Remote Play session. Dropping it stops the session and waits for
/// chiaki's threads to finish.
pub struct Session {
    raw: NonNull<sys::ChiakiSession>,
    handler: NonNull<HandlerCell>,
    started: bool,
    _log: Arc<Log>,
}

// SAFETY: the methods taking &self call chiaki functions that lock the
// session's own mutexes; the handler is only reached through its Mutex.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    /// Prepares a session (resolves the host, sets up crypto state). Nothing
    /// is sent until [`Session::start`].
    pub fn new(config: &SessionConfig, log: Arc<Log>, handler: Box<dyn Handler>) -> Result<Self> {
        crate::init()?;
        let host = CString::new(config.host.as_str())
            .map_err(|_| Error::from_code(sys::CHIAKI_ERR_PARSE_ADDR))?;
        let mut info = sys::ChiakiConnectInfo {
            ps5: config.registration.is_ps5(),
            host: host.as_ptr(),
            regist_key: config.registration.regist_key.map(|b| b as c_char),
            morning: config.registration.rp_key,
            video_profile: config.video.raw(),
            video_profile_auto_downgrade: config.auto_downgrade,
            enable_keyboard: false,
            enable_dualsense: config.enable_dualsense,
            audio_video_disabled: sys::CHIAKI_NONE_DISABLED,
            auto_regist: false,
            holepunch_session: ptr::null_mut(),
            rudp_sock: ptr::null_mut(),
            psn_account_id: [0; 8],
            packet_loss_max: config.packet_loss_max,
            enable_idr_on_fec_failure: config.idr_on_fec_failure,
        };

        let raw = NonNull::from(Box::leak(Box::<sys::ChiakiSession>::new_uninit()))
            .cast::<sys::ChiakiSession>();
        // SAFETY: raw is writable (init zeroes it first); info and the host
        // string are only read during the call; log outlives the session.
        let err = unsafe { sys::chiaki_session_init(raw.as_ptr(), &mut info, log.as_ptr()) };
        if let Err(e) = Error::check(err) {
            // init cleans up after itself on failure.
            // SAFETY: allocated above, not referenced by chiaki.
            unsafe {
                drop(Box::from_raw(
                    raw.as_ptr().cast::<MaybeUninit<sys::ChiakiSession>>(),
                ))
            };
            return Err(e);
        }

        let handler: NonNull<HandlerCell> = NonNull::from(Box::leak(Box::new(HandlerCell {
            handler: Mutex::new(handler),
            session: raw,
            recv_buffer: config.recv_buffer,
        })));
        let user = handler.as_ptr().cast::<c_void>();
        // SAFETY: the session is initialized and its threads are not running
        // yet, so plain field writes are fine (what session.h's inline
        // setters do). Senkusha keeps a non-zero MTU (chiaki-sys's patch).
        unsafe {
            let s = &mut *raw.as_ptr();
            if let Some(mtu) = config.mtu {
                s.mtu_in = mtu;
                s.mtu_out = mtu;
            }
            s.event_cb = Some(event_trampoline);
            s.event_cb_user = user;
            s.video_sample_cb = Some(video_trampoline);
            s.video_sample_cb_user = user;
            s.audio_sink = sys::ChiakiAudioSink {
                user,
                header_cb: Some(audio_header_trampoline),
                frame_cb: Some(audio_frame_trampoline),
            };
        }
        Ok(Session {
            raw,
            handler,
            started: false,
            _log: log,
        })
    }

    /// Starts the session thread. Progress arrives as [`Event`]s, ending with
    /// [`Event::Quit`].
    pub fn start(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        // SAFETY: initialized, not started.
        Error::check(unsafe { sys::chiaki_session_start(self.raw.as_ptr()) })?;
        self.started = true;
        Ok(())
    }

    /// Asks the session to end; [`Event::Quit`] follows.
    pub fn stop(&self) {
        // SAFETY: initialized; stop locks the session's state mutex.
        unsafe { sys::chiaki_session_stop(self.raw.as_ptr()) };
    }

    /// Replaces the controller state sent to the console. Before
    /// [`Event::Connected`] it is kept and sent once the stream is up.
    pub fn set_controller_state(&self, state: &ControllerState) -> Result<()> {
        let mut raw = state.0;
        // SAFETY: initialized; the call copies the state under a mutex.
        Error::check(unsafe {
            sys::chiaki_session_set_controller_state(self.raw.as_ptr(), &mut raw)
        })
    }

    /// Asks the console for a keyframe, e.g. after a picture failed to
    /// decode somewhere chiaki can't see.
    pub fn request_idr(&self) -> Result<()> {
        // SAFETY: initialized; sends on the stream connection, which checks
        // its own state.
        Error::check(unsafe { sys::chiaki_session_request_idr(self.raw.as_ptr()) })
    }

    /// Tells the console that frames `first..=last` (its frame indices) never
    /// made it, so it encodes the next ones against frames that did. Only
    /// while connected.
    pub fn report_lost_frames(&self, first: u16, last: u16) -> Result<()> {
        // SAFETY: initialized; sends on the stream connection's Takion like
        // `request_idr`, which chiaki also does from other threads.
        Error::check(unsafe {
            sys::stream_connection_send_corrupt_frame(
                &mut (*self.raw.as_ptr()).stream_connection,
                first,
                last,
            )
        })
    }

    /// Answers [`Event::LoginPinRequest`].
    pub fn set_login_pin(&self, pin: &str) -> Result<()> {
        // SAFETY: initialized; the call copies the PIN under a mutex.
        Error::check(unsafe {
            sys::chiaki_session_set_login_pin(self.raw.as_ptr(), pin.as_ptr(), pin.len())
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: initialized above. After join no chiaki thread runs, so the
        // handler is no longer reachable; fini then frees chiaki's state.
        unsafe {
            if self.started {
                sys::chiaki_session_stop(self.raw.as_ptr());
                sys::chiaki_session_join(self.raw.as_ptr());
            }
            sys::chiaki_session_fini(self.raw.as_ptr());
            drop(Box::from_raw(
                self.raw.as_ptr().cast::<MaybeUninit<sys::ChiakiSession>>(),
            ));
            drop(Box::from_raw(self.handler.as_ptr()));
        }
    }
}

/// Runs `f` on the handler behind `user`. A panic is logged and swallowed:
/// it must not unwind into C. A poisoned lock is still used, since a handler
/// that panicked once may well work for the next sample.
fn with_handler<R>(user: *mut c_void, fallback: R, f: impl FnOnce(&mut dyn Handler) -> R) -> R {
    let cell = cell(user);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut handler = cell.handler.lock().unwrap_or_else(PoisonError::into_inner);
        f(handler.as_mut())
    }));
    result.unwrap_or_else(|_| {
        log::error!(target: "chiaki", "session handler panicked");
        fallback
    })
}

fn cell<'a>(user: *mut c_void) -> &'a HandlerCell {
    // SAFETY: user is the HandlerCell set in Session::new, alive until after
    // the session's threads are joined.
    unsafe { &*user.cast::<HandlerCell>() }
}

unsafe extern "C" fn event_trampoline(event: *mut sys::ChiakiEvent, user: *mut c_void) {
    // SAFETY: chiaki passes an event valid for the call.
    let event = unsafe { Event::from_raw(&*event) };
    if event == Event::Connected
        && let Some(bytes) = cell(user).recv_buffer
    {
        // SAFETY: connected means the stream connection's Takion socket is
        // open, and it stays open until the session quits.
        let sock = unsafe { (*cell(user).session.as_ptr()).stream_connection.takion.sock };
        match set_recv_buffer(sock, bytes) {
            Ok(got) => log::info!(target: "chiaki", "stream socket receive buffer: {got} bytes"),
            Err(e) => {
                log::warn!(target: "chiaki", "can't enlarge the stream socket's receive buffer: {e}")
            }
        }
    }
    with_handler(user, (), |h| h.event(event));
}

/// Asks for `bytes` of SO_RCVBUF and returns what the kernel granted (it
/// doubles the request for its own bookkeeping, and caps it at rmem_max).
fn set_recv_buffer(sock: libc::c_int, bytes: u32) -> std::io::Result<u32> {
    let want = libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX);
    let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: sock is a socket; the option value is a c_int of len bytes.
    let r = unsafe {
        libc::setsockopt(
            sock,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&want as *const libc::c_int).cast(),
            len,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut got: libc::c_int = 0;
    let mut got_len = len;
    // SAFETY: as above; got is writable for got_len bytes.
    let r = unsafe {
        libc::getsockopt(
            sock,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&mut got as *mut libc::c_int).cast(),
            &mut got_len,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(got.max(0) as u32)
}

unsafe extern "C" fn video_trampoline(
    buf: *mut u8,
    buf_size: usize,
    frames_lost: i32,
    frame_recovered: bool,
    user: *mut c_void,
) -> bool {
    let data = if buf.is_null() || buf_size == 0 {
        &[][..]
    } else {
        // SAFETY: chiaki passes buf_size readable bytes, valid for the call.
        unsafe { std::slice::from_raw_parts(buf, buf_size) }
    };
    // SAFETY: chiaki calls this from its video receiver, on the thread that
    // owns frame_index_cur, with the receiver alive.
    let frame_index = unsafe {
        let receiver = (*cell(user).session.as_ptr())
            .stream_connection
            .video_receiver;
        if receiver.is_null() {
            0
        } else {
            (*receiver).frame_index_cur as u16
        }
    };
    with_handler(user, true, |h| {
        h.video(VideoSample {
            data,
            frame_index,
            frames_lost,
            recovered: frame_recovered,
        })
    })
}

unsafe extern "C" fn audio_header_trampoline(
    header: *mut sys::ChiakiAudioHeader,
    user: *mut c_void,
) {
    // SAFETY: chiaki passes a header valid for the call.
    let h = unsafe { &*header };
    let header = AudioHeader {
        channels: h.channels,
        bits: h.bits,
        rate: h.rate,
        frame_size: h.frame_size,
    };
    with_handler(user, (), |handler| handler.audio_header(header));
}

unsafe extern "C" fn audio_frame_trampoline(buf: *mut u8, buf_size: usize, user: *mut c_void) {
    if buf.is_null() {
        return;
    }
    // SAFETY: chiaki passes buf_size readable bytes, valid for the call.
    let data = unsafe { std::slice::from_raw_parts(buf, buf_size) };
    with_handler(user, (), |h| h.audio_frame(data));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_match_chiaki() {
        let p = VideoProfile::preset(1080, 60, Codec::H265).unwrap();
        assert_eq!(
            (p.width, p.height, p.max_fps, p.bitrate_kbps, p.codec),
            (1920, 1080, 60, 15000, Codec::H265)
        );
        let p = VideoProfile::preset(720, 30, Codec::H264).unwrap();
        assert_eq!(
            (p.width, p.height, p.max_fps, p.bitrate_kbps),
            (1280, 720, 30, 10000)
        );
        assert!(VideoProfile::preset(1440, 60, Codec::H264).is_none());
        assert!(VideoProfile::preset(1080, 120, Codec::H264).is_none());
    }

    #[test]
    fn the_receive_buffer_grows_past_chiakis() {
        use std::os::fd::AsRawFd;
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        // chiaki's own 100 KiB comes back doubled; 1 MiB gets well past it
        // even where rmem_max is the usual 208 KiB.
        let small = set_recv_buffer(sock.as_raw_fd(), 0x19000).unwrap();
        let big = set_recv_buffer(sock.as_raw_fd(), 1 << 20).unwrap();
        assert!(big > small, "{small} -> {big}");
        assert!(set_recv_buffer(-1, 1 << 20).is_err());
    }

    #[test]
    fn quit_reasons() {
        assert!(!QuitReason(sys::CHIAKI_QUIT_REASON_STOPPED).is_error());
        assert!(QuitReason(sys::CHIAKI_QUIT_REASON_SESSION_REQUEST_RP_IN_USE).is_error());
        assert!(
            !QuitReason(sys::CHIAKI_QUIT_REASON_SESSION_REQUEST_RP_IN_USE)
                .message()
                .is_empty()
        );
    }
}
