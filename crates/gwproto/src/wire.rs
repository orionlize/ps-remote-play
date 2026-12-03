// SPDX-License-Identifier: AGPL-3.0-only
//! The media protocol's datagrams. Every one starts with the same header;
//! all numbers are little-endian. Datagrams stay within [`MAX_DATAGRAM`]
//! bytes so they fit Tailscale's 1280-byte MTU over IPv6 too (40 + 8 bytes
//! of headers) and never fragment.

use std::fmt;

pub const VERSION: u8 = 1;
/// UDP payload limit: 1280 (Tailscale's MTU) - 40 (IPv6) - 8 (UDP) = 1232,
/// rounded down.
pub const MAX_DATAGRAM: usize = 1200;
pub const HEADER_LEN: usize = 18;
pub const VIDEO_HEADER_LEN: usize = 18;
/// Bytes of video per shard: what's left of a datagram.
pub const SHARD_LEN: usize = MAX_DATAGRAM - HEADER_LEN - VIDEO_HEADER_LEN;
/// Bytes a reliable message may carry.
pub const MAX_MSG: usize = MAX_DATAGRAM - HEADER_LEN - 4;
pub const TOKEN_LEN: usize = 16;
/// The sequence number of a message outside the ordered stream: delivered
/// on arrival, not acknowledged. For last words sent along with a `Bye`
/// (the session ended, taken over), which can't wait for a resend.
pub const OOB_SEQ: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Client → gateway: attach (or re-attach from a new address) with the
    /// token the control connection handed out.
    Hello = 1,
    /// Gateway → client: the token was good; this address gets the stream.
    Welcome = 2,
    Video = 3,
    Audio = 4,
    /// A reliable, ordered message (either way); see `msg`.
    Msg = 5,
    /// Acknowledges messages: everything before `next` arrived.
    Ack = 6,
    /// Client → gateway: controller states.
    Input = 7,
    /// Client → gateway: what arrived, the bandwidth estimate, repair requests.
    Feedback = 8,
    Ping = 9,
    Pong = 10,
    /// Gateway → client: filler for measuring the bandwidth before a stream.
    Probe = 11,
    Bye = 12,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::Hello,
            2 => Kind::Welcome,
            3 => Kind::Video,
            4 => Kind::Audio,
            5 => Kind::Msg,
            6 => Kind::Ack,
            7 => Kind::Input,
            8 => Kind::Feedback,
            9 => Kind::Ping,
            10 => Kind::Pong,
            11 => Kind::Probe,
            12 => Kind::Bye,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    /// Which attachment (one client's hold on one console session) the
    /// datagram belongs to.
    pub session: u64,
    /// Per direction, one up per datagram: gaps are losses.
    pub seq: u32,
    /// The sender's clock when it sent this, in microseconds (wraps).
    pub time_us: u32,
}

/// `a` comes after `b` in a wrapping 32-bit sequence.
pub fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Video frame flags.
pub const FRAME_KEY: u8 = 1;
/// The gateway's chiaki rebuilt this frame from a missing reference.
pub const FRAME_RECOVERED: u8 = 2;

/// One shard of a video frame. A frame is cut into `SHARD_LEN` pieces
/// (the last zero-padded), grouped into blocks that each carry their own
/// parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShard<'a> {
    /// The gateway's frame counter (no gaps on the gateway's side).
    pub frame: u32,
    /// The console's frame counter, which reports of lost frames go back in.
    pub ps5_index: u16,
    pub flags: u8,
    pub block: u8,
    pub blocks: u8,
    /// Data shards in this block.
    pub k: u8,
    /// Shard index within the block: data below `k`, parity from `k`.
    pub index: u8,
    /// The block's first data shard, counted in the whole frame.
    pub first_shard: u16,
    pub frame_len: u32,
    pub data: &'a [u8],
}

/// A request to repair one block: `have` of its shards arrived so far.
/// `block == WHOLE_FRAME` asks for a frame of which nothing arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nack {
    pub frame: u32,
    pub block: u8,
    pub have: u8,
}

pub const WHOLE_FRAME: u8 = 0xff;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feedback {
    /// The highest datagram sequence number seen.
    pub highest: u32,
    /// Datagrams received since the start (wraps); with `highest`, the
    /// gateway works out the loss rate between two feedbacks.
    pub received: u32,
    /// The receiver's delay-based bandwidth estimate, kbit/s (0: none yet).
    pub estimate_kbps: u32,
    /// What actually arrived over the last half second, kbit/s.
    pub receive_kbps: u32,
    /// 0 normal, 1 the queue is growing (overuse), 2 draining (underuse).
    pub delay_state: u8,
    pub nacks: Vec<Nack>,
}

/// Controller state on the wire: buttons as bits in the order of
/// `chiaki::controller::Button::ALL`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PadState {
    pub buttons: u32,
    pub l2: u8,
    pub r2: u8,
    pub left: (i16, i16),
    pub right: (i16, i16),
}

impl PadState {
    pub const IDLE: PadState = PadState {
        buttons: 0,
        l2: 0,
        r2: 0,
        left: (0, 0),
        right: (0, 0),
    };
    const LEN: usize = 14;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ByeReason {
    /// Client: done; end the console session too.
    End = 0,
    /// Client: going away for now; keep the console session.
    Detach = 1,
    /// Gateway: another device took the console over.
    TakenOver = 2,
    /// Gateway: the console session is over.
    Ended = 3,
    /// Gateway: no such attachment (it expired, or the gateway restarted).
    Unknown = 4,
}

impl ByeReason {
    fn from_u8(v: u8) -> Option<ByeReason> {
        Some(match v {
            0 => ByeReason::End,
            1 => ByeReason::Detach,
            2 => ByeReason::TakenOver,
            3 => ByeReason::Ended,
            4 => ByeReason::Unknown,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body<'a> {
    Hello {
        token: [u8; TOKEN_LEN],
    },
    Welcome,
    Video(VideoShard<'a>),
    /// Opus frames, newest (`seq`) first, then the ones before it again, so
    /// a lost datagram costs nothing.
    Audio {
        seq: u32,
        frames: Vec<&'a [u8]>,
    },
    Msg {
        seq: u32,
        payload: &'a [u8],
    },
    Ack {
        next: u32,
    },
    /// Controller states, newest (`seq`) first, then the ones before it.
    Input {
        seq: u32,
        states: Vec<PadState>,
    },
    Feedback(Feedback),
    Ping,
    /// Answers a ping: its `time_us`, for the pinger's round trip.
    Pong {
        echo_us: u32,
    },
    Probe {
        id: u16,
        index: u16,
        count: u16,
    },
    Bye(ByeReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet<'a> {
    pub header: Header,
    pub body: Body<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    Short,
    Version(u8),
    Kind(u8),
    Malformed,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Short => f.write_str("truncated datagram"),
            WireError::Version(v) => write!(f, "protocol version {v}, expected {VERSION}"),
            WireError::Kind(k) => write!(f, "unknown datagram kind {k}"),
            WireError::Malformed => f.write_str("malformed datagram"),
        }
    }
}

impl std::error::Error for WireError {}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        if self.0.len() < n {
            return Err(WireError::Short);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i16(&mut self) -> Result<i16, WireError> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}

/// Reads just the header, e.g. to route a datagram to its session.
pub fn parse_header(buf: &[u8]) -> Result<Header, WireError> {
    let mut r = Reader(buf);
    let version = r.u8()?;
    if version != VERSION {
        return Err(WireError::Version(version));
    }
    let kind = r.u8()?;
    let kind = Kind::from_u8(kind).ok_or(WireError::Kind(kind))?;
    Ok(Header {
        kind,
        session: r.u64()?,
        seq: r.u32()?,
        time_us: r.u32()?,
    })
}

pub fn parse(buf: &[u8]) -> Result<Packet<'_>, WireError> {
    let header = parse_header(buf)?;
    let mut r = Reader(&buf[HEADER_LEN..]);
    let body = match header.kind {
        Kind::Hello => Body::Hello {
            token: r.take(TOKEN_LEN)?.try_into().unwrap(),
        },
        Kind::Welcome => Body::Welcome,
        Kind::Video => {
            let frame = r.u32()?;
            let ps5_index = r.u16()?;
            let flags = r.u8()?;
            let block = r.u8()?;
            let blocks = r.u8()?;
            let k = r.u8()?;
            let index = r.u8()?;
            let _reserved = r.u8()?;
            let first_shard = r.u16()?;
            let frame_len = r.u32()?;
            let data = r.rest();
            if k == 0 || blocks == 0 || block >= blocks || data.is_empty() {
                return Err(WireError::Malformed);
            }
            Body::Video(VideoShard {
                frame,
                ps5_index,
                flags,
                block,
                blocks,
                k,
                index,
                first_shard,
                frame_len,
                data,
            })
        }
        Kind::Audio => {
            let seq = r.u32()?;
            let n = r.u8()?;
            let mut frames = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let len = r.u16()? as usize;
                frames.push(r.take(len)?);
            }
            Body::Audio { seq, frames }
        }
        Kind::Msg => Body::Msg {
            seq: r.u32()?,
            payload: r.rest(),
        },
        Kind::Ack => Body::Ack { next: r.u32()? },
        Kind::Input => {
            let seq = r.u32()?;
            let n = r.u8()?;
            let mut states = Vec::with_capacity(n as usize);
            for _ in 0..n {
                states.push(PadState {
                    buttons: r.u32()?,
                    l2: r.u8()?,
                    r2: r.u8()?,
                    left: (r.i16()?, r.i16()?),
                    right: (r.i16()?, r.i16()?),
                });
            }
            Body::Input { seq, states }
        }
        Kind::Feedback => {
            let highest = r.u32()?;
            let received = r.u32()?;
            let estimate_kbps = r.u32()?;
            let receive_kbps = r.u32()?;
            let delay_state = r.u8()?;
            let n = r.u8()?;
            let mut nacks = Vec::with_capacity(n as usize);
            for _ in 0..n {
                nacks.push(Nack {
                    frame: r.u32()?,
                    block: r.u8()?,
                    have: r.u8()?,
                });
            }
            Body::Feedback(Feedback {
                highest,
                received,
                estimate_kbps,
                receive_kbps,
                delay_state,
                nacks,
            })
        }
        Kind::Ping => Body::Ping,
        Kind::Pong => Body::Pong { echo_us: r.u32()? },
        Kind::Probe => Body::Probe {
            id: r.u16()?,
            index: r.u16()?,
            count: r.u16()?,
        },
        Kind::Bye => {
            let v = r.u8()?;
            Body::Bye(ByeReason::from_u8(v).ok_or(WireError::Malformed)?)
        }
    };
    Ok(Packet { header, body })
}

/// Builds datagrams into a reusable buffer.
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Default for Writer {
    fn default() -> Self {
        Writer {
            buf: Vec::with_capacity(MAX_DATAGRAM),
        }
    }
}

impl Writer {
    fn header(&mut self, h: &Header) {
        self.buf.clear();
        self.buf.push(VERSION);
        self.buf.push(h.kind as u8);
        self.buf.extend_from_slice(&h.session.to_le_bytes());
        self.buf.extend_from_slice(&h.seq.to_le_bytes());
        self.buf.extend_from_slice(&h.time_us.to_le_bytes());
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes `body` under `header` (whose kind must match) and returns the
    /// datagram. Panics if it would exceed [`MAX_DATAGRAM`]: callers size
    /// what they put in.
    pub fn write(&mut self, header: Header, body: &Body<'_>) -> &[u8] {
        let header = Header {
            kind: kind_of(body),
            ..header
        };
        self.header(&header);
        match body {
            Body::Hello { token } => self.buf.extend_from_slice(token),
            Body::Welcome | Body::Ping => {}
            Body::Video(v) => {
                self.u32(v.frame);
                self.u16(v.ps5_index);
                self.u8(v.flags);
                self.u8(v.block);
                self.u8(v.blocks);
                self.u8(v.k);
                self.u8(v.index);
                self.u8(0);
                self.u16(v.first_shard);
                self.u32(v.frame_len);
                self.buf.extend_from_slice(v.data);
            }
            Body::Audio { seq, frames } => {
                self.u32(*seq);
                self.u8(frames.len() as u8);
                for f in frames {
                    self.u16(f.len() as u16);
                    self.buf.extend_from_slice(f);
                }
            }
            Body::Msg { seq, payload } => {
                self.u32(*seq);
                self.buf.extend_from_slice(payload);
            }
            Body::Ack { next } => self.u32(*next),
            Body::Input { seq, states } => {
                self.u32(*seq);
                self.u8(states.len() as u8);
                for s in states {
                    self.u32(s.buttons);
                    self.u8(s.l2);
                    self.u8(s.r2);
                    self.i16(s.left.0);
                    self.i16(s.left.1);
                    self.i16(s.right.0);
                    self.i16(s.right.1);
                }
            }
            Body::Feedback(f) => {
                self.u32(f.highest);
                self.u32(f.received);
                self.u32(f.estimate_kbps);
                self.u32(f.receive_kbps);
                self.u8(f.delay_state);
                self.u8(f.nacks.len() as u8);
                for n in &f.nacks {
                    self.u32(n.frame);
                    self.u8(n.block);
                    self.u8(n.have);
                }
            }
            Body::Pong { echo_us } => self.u32(*echo_us),
            Body::Probe { id, index, count } => {
                self.u16(*id);
                self.u16(*index);
                self.u16(*count);
                self.buf.resize(MAX_DATAGRAM, 0);
            }
            Body::Bye(reason) => self.u8(*reason as u8),
        }
        assert!(
            self.buf.len() <= MAX_DATAGRAM,
            "{:?} datagram of {} bytes",
            header.kind,
            self.buf.len()
        );
        &self.buf
    }
}

pub fn kind_of(body: &Body<'_>) -> Kind {
    match body {
        Body::Hello { .. } => Kind::Hello,
        Body::Welcome => Kind::Welcome,
        Body::Video(_) => Kind::Video,
        Body::Audio { .. } => Kind::Audio,
        Body::Msg { .. } => Kind::Msg,
        Body::Ack { .. } => Kind::Ack,
        Body::Input { .. } => Kind::Input,
        Body::Feedback(_) => Kind::Feedback,
        Body::Ping => Kind::Ping,
        Body::Pong { .. } => Kind::Pong,
        Body::Probe { .. } => Kind::Probe,
        Body::Bye(_) => Kind::Bye,
    }
}

/// Most input states one datagram repeats.
pub const INPUT_HISTORY: usize = 4;
/// Most repair requests in one feedback.
pub const MAX_NACKS: usize = (MAX_DATAGRAM - HEADER_LEN - 18) / 6;
/// Room for audio frames in one datagram.
pub const AUDIO_ROOM: usize = MAX_DATAGRAM - HEADER_LEN - 5;

const _: () = assert!(HEADER_LEN + 5 + INPUT_HISTORY * PadState::LEN <= MAX_DATAGRAM);

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(body: Body<'_>) {
        let header = Header {
            kind: kind_of(&body),
            session: 0x0123_4567_89ab_cdef,
            seq: 77,
            time_us: 123_456,
        };
        let mut w = Writer::default();
        let bytes = w.write(header, &body).to_vec();
        let p = parse(&bytes).unwrap();
        assert_eq!(p.header, header);
        assert_eq!(p.body, body);
    }

    #[test]
    fn every_kind_round_trips() {
        round_trip(Body::Hello {
            token: [7; TOKEN_LEN],
        });
        round_trip(Body::Welcome);
        let data = vec![9u8; SHARD_LEN];
        round_trip(Body::Video(VideoShard {
            frame: 5,
            ps5_index: 65535,
            flags: FRAME_KEY,
            block: 1,
            blocks: 3,
            k: 40,
            index: 50,
            first_shard: 40,
            frame_len: 123_456,
            data: &data,
        }));
        round_trip(Body::Audio {
            seq: 9,
            frames: vec![&[1, 2, 3], &[], &[4]],
        });
        round_trip(Body::Msg {
            seq: 3,
            payload: b"{\"x\":1}",
        });
        round_trip(Body::Ack { next: 4 });
        round_trip(Body::Input {
            seq: 10,
            states: vec![
                PadState {
                    buttons: 5,
                    l2: 255,
                    r2: 1,
                    left: (-32768, 32767),
                    right: (0, -1),
                };
                INPUT_HISTORY
            ],
        });
        round_trip(Body::Feedback(Feedback {
            highest: u32::MAX,
            received: 1,
            estimate_kbps: 15_000,
            receive_kbps: 14_000,
            delay_state: 1,
            nacks: vec![
                Nack {
                    frame: 1,
                    block: 0,
                    have: 3
                };
                MAX_NACKS
            ],
        }));
        round_trip(Body::Ping);
        round_trip(Body::Pong { echo_us: 99 });
        round_trip(Body::Probe {
            id: 1,
            index: 2,
            count: 3,
        });
        round_trip(Body::Bye(ByeReason::TakenOver));
    }

    #[test]
    fn junk_is_refused() {
        assert_eq!(parse(&[]), Err(WireError::Short));
        assert_eq!(parse(&[2, 1]), Err(WireError::Version(2)));
        let mut w = Writer::default();
        let h = Header {
            kind: Kind::Bye,
            session: 1,
            seq: 1,
            time_us: 1,
        };
        let mut bytes = w.write(h, &Body::Bye(ByeReason::End)).to_vec();
        bytes[1] = 99;
        assert_eq!(parse(&bytes), Err(WireError::Kind(99)));
        bytes[1] = Kind::Bye as u8;
        *bytes.last_mut().unwrap() = 42;
        assert_eq!(parse(&bytes), Err(WireError::Malformed));
        // A video header with nothing after it.
        let mut v = bytes[..HEADER_LEN].to_vec();
        v[1] = Kind::Video as u8;
        v.extend_from_slice(&[0; VIDEO_HEADER_LEN]);
        assert_eq!(parse(&v), Err(WireError::Malformed));
    }

    #[test]
    fn sequence_order_wraps() {
        assert!(seq_after(1, 0));
        assert!(seq_after(0, u32::MAX));
        assert!(!seq_after(5, 5));
        assert!(!seq_after(u32::MAX, 0));
    }
}
