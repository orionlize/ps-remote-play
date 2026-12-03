// SPDX-License-Identifier: AGPL-3.0-only
//! Slice headers, via chiaki's parser: which earlier frame a P-frame
//! references, and rewriting that reference. chiaki's own video receiver
//! does this for losses between the console and it; a gateway client needs
//! the same for losses between the gateway and itself ([`RefTracker`]).

use std::sync::Arc;

use crate::session::Codec;
use crate::{Log, sys};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    I,
    P,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slice {
    pub kind: SliceType,
    /// For a P-frame: how many frames back its reference is, minus one
    /// (0 is the frame just before). 0xff when it doesn't say.
    pub reference_frame: u32,
}

pub struct Bitstream {
    raw: Box<sys::ChiakiBitstream>,
    _log: Arc<Log>,
}

// SAFETY: the parser state is owned and only used through &mut self; its
// one pointer is to the Log held alongside, which is Send and Sync.
unsafe impl Send for Bitstream {}

/// Slice headers are a few dozen bytes; the parser only ever sees this much
/// of a frame (it scans the whole of what it's given for the NAL's end).
const SLICE_HEAD: usize = 512;

/// A copy for the parser, which wants it writable (chiaki-sys bounds its
/// reads, so malformed input ends it rather than spinning).
fn copy_of(data: &[u8], limit: usize) -> Vec<u8> {
    data[..data.len().min(limit)].to_vec()
}

impl Bitstream {
    pub fn new(codec: Codec, log: Arc<Log>) -> Self {
        let mut raw = Box::<sys::ChiakiBitstream>::default();
        // SAFETY: raw is writable; log outlives the bitstream (held below).
        unsafe { sys::chiaki_bitstream_init(&mut *raw, log.as_ptr(), codec.raw()) };
        Bitstream { raw, _log: log }
    }

    /// Reads the parameter sets that slice parsing depends on.
    pub fn header(&mut self, data: &[u8]) -> bool {
        let mut copy = data.to_vec();
        // SAFETY: copy is valid for its length; chiaki only reads it.
        unsafe {
            sys::chiaki_bitstream_header(&mut *self.raw, copy.as_mut_ptr(), copy.len() as u32)
        }
    }

    pub fn slice(&mut self, frame: &[u8]) -> Option<Slice> {
        let mut copy = copy_of(frame, SLICE_HEAD);
        let mut slice = sys::ChiakiBitstreamSlice::default();
        // SAFETY: as above; slice is writable.
        let ok = unsafe {
            sys::chiaki_bitstream_slice(
                &mut *self.raw,
                copy.as_mut_ptr(),
                copy.len() as u32,
                &mut slice,
            )
        };
        ok.then(|| Slice {
            kind: match slice.slice_type {
                sys::CHIAKI_BITSTREAM_SLICE_I => SliceType::I,
                sys::CHIAKI_BITSTREAM_SLICE_P => SliceType::P,
                _ => SliceType::Unknown,
            },
            reference_frame: slice.reference_frame,
        })
    }

    /// Points the frame's slice header at another earlier frame, in place
    /// (it flips flag bits in the header; the length stays).
    pub fn set_reference_frame(&mut self, frame: &mut [u8], reference_frame: u32) -> bool {
        let mut copy = copy_of(frame, SLICE_HEAD);
        // SAFETY: copy is valid and writable for its length.
        let ok = unsafe {
            sys::chiaki_bitstream_slice_set_reference_frame(
                &mut *self.raw,
                copy.as_mut_ptr(),
                copy.len() as u32,
                reference_frame,
            )
        };
        if ok {
            frame[..copy.len()].copy_from_slice(&copy);
        }
        ok
    }
}

/// What to do with a frame before decoding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Decode,
    /// Its reference was lost; it now points at an older frame we have
    /// (some smearing until the next clean frame, instead of a freeze).
    Rewritten {
        missing: u16,
        now: u16,
    },
    /// It needs a frame we don't have, and no older one will do.
    Drop {
        missing: u16,
    },
    /// Waiting for a keyframe; this isn't one.
    WaitKey,
}

/// The frames a decoder has, by the console's frame index, and what that
/// means for the next one: the same bookkeeping as chiaki's video receiver.
pub struct RefTracker {
    bitstream: Bitstream,
    refs: Vec<u16>,
    waiting_for_key: bool,
    /// The header parsed, so slice headers can be read; otherwise only
    /// the keyframe hints count.
    parsing: bool,
}

const REFS: usize = 16;

impl RefTracker {
    pub fn new(codec: Codec, log: Arc<Log>) -> Self {
        RefTracker {
            bitstream: Bitstream::new(codec, log),
            refs: Vec::with_capacity(REFS),
            waiting_for_key: true,
            parsing: false,
        }
    }

    /// New parameter sets: the frames before them are no use.
    pub fn header(&mut self, data: &[u8]) {
        self.parsing = self.bitstream.header(data);
        if !self.parsing {
            log::warn!(target: "chiaki", "can't parse the codec header; not checking references");
        }
        self.refs.clear();
        self.waiting_for_key = true;
    }

    /// Nothing decodes until the next keyframe (after a decoder error).
    pub fn wait_for_key(&mut self) {
        self.waiting_for_key = true;
    }

    pub fn waiting_for_key(&self) -> bool {
        self.waiting_for_key
    }

    fn have(&self, index: u16) -> bool {
        self.refs.contains(&index)
    }

    /// Checks (and if need be rewrites) frame `index` before decoding.
    /// `key`: the frame is known to be a keyframe (from its NAL units).
    pub fn check(&mut self, frame: &mut [u8], index: u16, key: bool) -> Verdict {
        if key {
            self.waiting_for_key = false;
            return Verdict::Decode;
        }
        let slice = if self.parsing {
            self.bitstream.slice(frame)
        } else {
            None
        };
        let Some(slice) = slice else {
            // Can't tell; let the decoder try.
            return if self.waiting_for_key {
                Verdict::WaitKey
            } else {
                Verdict::Decode
            };
        };
        if slice.kind == SliceType::I {
            self.waiting_for_key = false;
            return Verdict::Decode;
        }
        if self.waiting_for_key {
            return Verdict::WaitKey;
        }
        if slice.kind != SliceType::P || slice.reference_frame == 0xff {
            return Verdict::Decode;
        }
        let missing = index
            .wrapping_sub(slice.reference_frame as u16)
            .wrapping_sub(1);
        if self.have(missing) {
            return Verdict::Decode;
        }
        for i in slice.reference_frame + 1..REFS as u32 {
            let older = index.wrapping_sub(i as u16).wrapping_sub(1);
            if self.have(older) {
                if self.bitstream.set_reference_frame(frame, i) {
                    return Verdict::Rewritten {
                        missing,
                        now: older,
                    };
                }
                break;
            }
        }
        Verdict::Drop { missing }
    }

    /// Frame `index` decoded: later frames may reference it.
    pub fn decoded(&mut self, index: u16) {
        if self.refs.len() == REFS {
            self.refs.remove(0);
        }
        self.refs.push(index);
    }
}
