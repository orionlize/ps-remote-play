// SPDX-License-Identifier: AGPL-3.0-only
//! Video over the media protocol: the gateway cuts each frame into shards,
//! groups them into blocks with their own parity (`fec`), and on request
//! makes more parity for a block that came up short. The client puts frames
//! back together, rebuilds what FEC can, asks for repairs only while they can
//! still arrive in time, and gives a frame up at its deadline, so a loss
//! costs at most that long and never piles up delay.
//!
//! Both halves are plain state machines that take the time as an argument;
//! the gateway's and client's threads drive them, and the tests run them
//! against a simulated network.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::fec;
use crate::wire::{Body, FRAME_KEY, Nack, SHARD_LEN, VideoShard, WHOLE_FRAME};

/// Data shards per block at most. Bigger blocks spread parity over more
/// shards (better against bursts) but cost more to rebuild.
pub const MAX_BLOCK: usize = 64;

/// One shard ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shard {
    pub frame: u32,
    pub ps5_index: u16,
    pub flags: u8,
    pub block: u8,
    pub blocks: u8,
    pub k: u8,
    pub index: u8,
    pub first_shard: u16,
    pub frame_len: u32,
    pub data: Vec<u8>,
    /// Made to repair a loss rather than sent with the frame.
    pub repair: bool,
}

impl Shard {
    pub fn body(&self) -> Body<'_> {
        Body::Video(VideoShard {
            frame: self.frame,
            ps5_index: self.ps5_index,
            flags: self.flags,
            block: self.block,
            blocks: self.blocks,
            k: self.k,
            index: self.index,
            first_shard: self.first_shard,
            frame_len: self.frame_len,
            data: &self.data,
        })
    }
}

/// How a frame is cut: `n` shards of `shard_len` bytes in `blocks` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    shard_len: usize,
    shards: usize,
    blocks: usize,
}

impl Layout {
    fn of(len: usize) -> Layout {
        let shards = len.div_ceil(SHARD_LEN).max(1);
        // Even shards: a 200-byte frame goes as one 200-byte datagram.
        let shard_len = len.div_ceil(shards).max(1);
        let blocks = shards.div_ceil(MAX_BLOCK);
        Layout {
            shard_len,
            shards,
            blocks,
        }
    }

    /// (first shard, data shards) of block `b`: as even as they come.
    fn block(&self, b: usize) -> (usize, usize) {
        let base = self.shards / self.blocks;
        let extra = self.shards % self.blocks;
        let first = b * base + b.min(extra);
        (first, base + usize::from(b < extra))
    }
}

struct SentBlock {
    first: usize,
    k: usize,
    /// The next parity index to make (`k + next_parity` is the shard index).
    next_parity: usize,
    last_repair: Option<Instant>,
}

struct SentFrame {
    frame: u32,
    ps5_index: u16,
    flags: u8,
    frame_len: u32,
    layout: Layout,
    /// The frame, zero-padded to whole shards.
    data: Vec<u8>,
    blocks: Vec<SentBlock>,
    at: Instant,
}

impl SentFrame {
    fn shard(&self, b: usize, index: usize, data: Vec<u8>, repair: bool) -> Shard {
        let blk = &self.blocks[b];
        Shard {
            frame: self.frame,
            ps5_index: self.ps5_index,
            flags: self.flags,
            block: b as u8,
            blocks: self.blocks.len() as u8,
            k: blk.k as u8,
            index: index as u8,
            first_shard: blk.first as u16,
            frame_len: self.frame_len,
            data,
            repair,
        }
    }

    fn data_shard(&self, b: usize, j: usize) -> &[u8] {
        let first = self.blocks[b].first;
        let l = self.layout.shard_len;
        &self.data[(first + j) * l..(first + j + 1) * l]
    }

    /// The next `count` parity shards of block `b`; data shards again once
    /// the field runs out of parity rows.
    fn more_parity(&mut self, b: usize, count: usize, repair: bool) -> Vec<Shard> {
        let k = self.blocks[b].k;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let p = self.blocks[b].next_parity;
            if k + p >= fec::MAX_SHARDS {
                // Out of parity rows: send the data shards themselves.
                let j = (p - (fec::MAX_SHARDS - k)) % k;
                self.blocks[b].next_parity += 1;
                let data = self.data_shard(b, j).to_vec();
                out.push(self.shard(b, j, data, repair));
                continue;
            }
            let refs: Vec<&[u8]> = (0..k).map(|j| self.data_shard(b, j)).collect();
            let mut parity = vec![0u8; self.layout.shard_len];
            fec::encode_parity(&refs, p, &mut parity).expect("block within limits");
            self.blocks[b].next_parity += 1;
            out.push(self.shard(b, k + p, parity, repair));
        }
        out
    }
}

/// The gateway's half: frames in, shards out.
pub struct VideoSender {
    next_frame: u32,
    history: VecDeque<SentFrame>,
    /// Parity shards per data shard sent with each frame (0 to 1).
    parity: f32,
    /// Keyframes get this much more: everything after them depends on them.
    key_boost: f32,
    keep: Duration,
    stats: SenderStats,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SenderStats {
    pub frames: u64,
    pub data_shards: u64,
    pub parity_shards: u64,
    pub repair_shards: u64,
    /// Repair requests for frames already out of the history.
    pub repairs_too_late: u64,
}

impl Default for VideoSender {
    fn default() -> Self {
        VideoSender::new(0.1)
    }
}

impl VideoSender {
    pub fn new(parity: f32) -> Self {
        VideoSender {
            next_frame: 0,
            history: VecDeque::new(),
            parity: parity.clamp(0.0, 1.0),
            key_boost: 1.5,
            keep: Duration::from_millis(500),
            stats: SenderStats::default(),
        }
    }

    pub fn set_parity(&mut self, parity: f32) {
        self.parity = parity.clamp(0.0, 1.0);
    }

    pub fn parity(&self) -> f32 {
        self.parity
    }

    pub fn stats(&self) -> SenderStats {
        self.stats
    }

    /// The frame number the next frame will get.
    pub fn next_frame(&self) -> u32 {
        self.next_frame
    }

    /// Drops a frame from the history: it never went out whole (the
    /// gateway gave up on it), so repairing it would only waste the way.
    pub fn forget(&mut self, frame: u32) {
        self.history.retain(|f| f.frame != frame);
    }

    /// The console's index of a frame still in the history.
    pub fn ps5_index(&self, frame: u32) -> Option<u16> {
        self.find(frame).map(|f| f.ps5_index)
    }

    fn find(&self, frame: u32) -> Option<&SentFrame> {
        self.history.iter().find(|f| f.frame == frame)
    }

    /// Cuts a frame into its data and parity shards, in sending order.
    pub fn frame(&mut self, data: &[u8], ps5_index: u16, flags: u8, now: Instant) -> Vec<Shard> {
        while self
            .history
            .front()
            .is_some_and(|f| now.saturating_duration_since(f.at) > self.keep)
            || self.history.len() >= 256
        {
            self.history.pop_front();
        }
        let layout = Layout::of(data.len());
        let mut padded = data.to_vec();
        padded.resize(layout.shards * layout.shard_len, 0);
        let blocks = (0..layout.blocks)
            .map(|b| {
                let (first, k) = layout.block(b);
                SentBlock {
                    first,
                    k,
                    next_parity: 0,
                    last_repair: None,
                }
            })
            .collect();
        let mut sent = SentFrame {
            frame: self.next_frame,
            ps5_index,
            flags,
            frame_len: data.len() as u32,
            layout,
            data: padded,
            blocks,
            at: now,
        };
        self.next_frame = self.next_frame.wrapping_add(1);
        let ratio = if flags & FRAME_KEY != 0 {
            (self.parity * self.key_boost).min(1.0)
        } else {
            self.parity
        };
        let mut out = Vec::new();
        for b in 0..layout.blocks {
            let k = sent.blocks[b].k;
            for j in 0..k {
                let d = sent.data_shard(b, j).to_vec();
                out.push(sent.shard(b, j, d, false));
            }
            let m = if ratio <= 0.0 {
                0
            } else {
                ((k as f32 * ratio).ceil() as usize).clamp(1, fec::MAX_SHARDS - k)
            };
            out.extend(sent.more_parity(b, m, false));
            self.stats.data_shards += k as u64;
            self.stats.parity_shards += m as u64;
        }
        self.stats.frames += 1;
        self.history.push_back(sent);
        out
    }

    /// Answers a repair request with fresh parity: what the block still
    /// lacks, plus some margin at the current parity rate. Nothing if the
    /// frame is gone or the block was repaired less than `min_gap` ago (a
    /// repeated request while the last repair is still on its way).
    pub fn repair(&mut self, nack: Nack, min_gap: Duration, now: Instant) -> Vec<Shard> {
        let parity = self.parity;
        let Some(f) = self.history.iter_mut().find(|f| f.frame == nack.frame) else {
            self.stats.repairs_too_late += 1;
            return Vec::new();
        };
        let blocks: Vec<usize> = if nack.block == WHOLE_FRAME {
            (0..f.blocks.len()).collect()
        } else if (nack.block as usize) < f.blocks.len() {
            vec![nack.block as usize]
        } else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for b in blocks {
            let blk = &f.blocks[b];
            if blk
                .last_repair
                .is_some_and(|at| now.saturating_duration_since(at) < min_gap)
            {
                continue;
            }
            let have = if nack.block == WHOLE_FRAME {
                0
            } else {
                nack.have as usize
            };
            let need = blk.k.saturating_sub(have).max(1);
            let count = need + (need as f32 * parity).ceil() as usize;
            f.blocks[b].last_repair = Some(now);
            out.extend(f.more_parity(b, count, true));
        }
        self.stats.repair_shards += out.len() as u64;
        out
    }
}

/// A frame the client put back together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame: u32,
    pub ps5_index: u16,
    pub flags: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoOut {
    Frame(Frame),
    /// Frames given up at their deadline, `first..=last`.
    Lost {
        first: u32,
        last: u32,
    },
}

struct BlockAsm {
    k: usize,
    first: usize,
    shards: Vec<Option<Vec<u8>>>,
    have: usize,
    done: bool,
    nacked: Option<Instant>,
    nacks: u32,
}

struct FrameAsm {
    ps5_index: u16,
    flags: u8,
    frame_len: usize,
    shard_len: usize,
    blocks: Vec<Option<BlockAsm>>,
    first_seen: Instant,
    last_seen: Instant,
    whole_nacked: Option<Instant>,
    whole_nacks: u32,
    complete: bool,
}

impl FrameAsm {
    fn assemble(&self) -> Vec<u8> {
        let mut data = vec![0u8; self.frame_len.div_ceil(self.shard_len) * self.shard_len];
        for blk in self.blocks.iter().flatten() {
            for j in 0..blk.k {
                let off = (blk.first + j) * self.shard_len;
                let shard = blk.shards[j].as_deref().unwrap_or(&[]);
                let end = (off + shard.len()).min(data.len());
                if off < end {
                    data[off..end].copy_from_slice(&shard[..end - off]);
                }
            }
        }
        data.truncate(self.frame_len);
        data
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverStats {
    pub shards: u64,
    /// Shards for frames already delivered or given up.
    pub late_shards: u64,
    pub duplicate_shards: u64,
    /// Blocks that needed parity to come out whole.
    pub fec_blocks: u64,
    /// Blocks that only came out whole after a repair request.
    pub repaired_blocks: u64,
    pub nacks: u64,
    pub frames: u64,
    pub lost_frames: u64,
}

/// The client's half: shards in, whole frames (or losses) out, in order.
pub struct VideoReceiver {
    frames: BTreeMap<u32, FrameAsm>,
    next: u32,
    /// How long after its first shard (or, for a frame nothing of arrived,
    /// after the next frame's first) a frame is waited for.
    deadline: Duration,
    rtt: Duration,
    stats: ReceiverStats,
}

/// A frame is waited for this long before repairs are asked for, in case
/// its shards are just reordered.
const REORDER_WAIT: Duration = Duration::from_millis(3);
/// Frames in progress at most; the oldest are given up beyond it.
const MAX_PENDING: usize = 240;
/// Keyframes are waited for this many times as long: they're several
/// times bigger (so take that much longer to arrive), and nothing after
/// them decodes without them.
const KEY_DEADLINE_FACTOR: u32 = 4;
/// More frames than this missing in a row are given up without asking.
const MAX_REPAIR_GAP: usize = 3;
/// The newest frame is asked about only after this long without a shard
/// (its tail may be lost and nothing after it yet); otherwise frames are
/// asked about once a later one started arriving, since the sender sends
/// frames in order.
const TAIL_WAIT: Duration = Duration::from_millis(25);
/// Repairs are asked again no sooner than this, however short the round
/// trip: the answer waits behind whatever the sender has queued.
const MIN_RESEND: Duration = Duration::from_millis(20);
/// Asks per block (or missing frame) at most: past that, the way is losing
/// repairs as fast as they come, and the deadline will settle it.
const MAX_ASKS: u32 = 3;

impl VideoReceiver {
    pub fn new(deadline: Duration) -> Self {
        VideoReceiver {
            frames: BTreeMap::new(),
            next: 0,
            deadline,
            rtt: Duration::from_millis(50),
            stats: ReceiverStats::default(),
        }
    }

    pub fn set_deadline(&mut self, deadline: Duration) {
        self.deadline = deadline;
    }

    pub fn set_rtt(&mut self, rtt: Duration) {
        self.rtt = rtt;
    }

    pub fn stats(&self) -> ReceiverStats {
        self.stats
    }

    pub fn put(&mut self, s: &VideoShard<'_>, now: Instant) {
        self.stats.shards += 1;
        if s.frame < self.next {
            self.stats.late_shards += 1;
            return;
        }
        let f = self.frames.entry(s.frame).or_insert_with(|| FrameAsm {
            ps5_index: 0,
            flags: 0,
            frame_len: 0,
            shard_len: 0,
            blocks: Vec::new(),
            first_seen: now,
            last_seen: now,
            whole_nacked: None,
            whole_nacks: 0,
            complete: false,
        });
        if f.blocks.is_empty() {
            // New, or a placeholder for a frame that was asked for whole.
            f.ps5_index = s.ps5_index;
            f.flags = s.flags;
            f.frame_len = s.frame_len as usize;
            f.shard_len = s.data.len();
            f.blocks = (0..s.blocks).map(|_| None).collect();
        }
        f.last_seen = now;
        if f.complete
            || s.block as usize >= f.blocks.len()
            || s.data.len() != f.shard_len
            || s.frame_len as usize != f.frame_len
        {
            self.stats.duplicate_shards += 1;
            return;
        }
        let blk = f.blocks[s.block as usize].get_or_insert_with(|| BlockAsm {
            k: s.k as usize,
            first: s.first_shard as usize,
            shards: Vec::new(),
            have: 0,
            done: false,
            nacked: None,
            nacks: 0,
        });
        let i = s.index as usize;
        if blk.done || blk.shards.get(i).is_some_and(Option::is_some) {
            self.stats.duplicate_shards += 1;
            return;
        }
        if blk.shards.len() <= i {
            blk.shards.resize(i + 1, None);
        }
        blk.shards[i] = Some(s.data.to_vec());
        blk.have += 1;
        if blk.have >= blk.k {
            if blk.shards.len() < blk.k {
                blk.shards.resize(blk.k, None);
            }
            let needed_fec = blk.shards[..blk.k].iter().any(Option::is_none);
            if fec::reconstruct(blk.k, &mut blk.shards).is_ok() {
                blk.done = true;
                blk.shards.truncate(blk.k);
                if needed_fec {
                    self.stats.fec_blocks += 1;
                }
                if blk.nacks > 0 {
                    self.stats.repaired_blocks += 1;
                }
            }
        }
        if f.blocks.iter().all(|b| b.as_ref().is_some_and(|b| b.done)) {
            f.complete = true;
        }
    }

    /// When frame `n` stops being waited for, if anything has arrived to
    /// say it exists.
    fn due(&self, n: u32) -> Option<Instant> {
        match self.frames.get(&n) {
            Some(f) if f.flags & FRAME_KEY != 0 => {
                Some(f.first_seen + self.deadline * KEY_DEADLINE_FACTOR)
            }
            Some(f) => Some(f.first_seen + self.deadline),
            None => self
                .frames
                .range(n..)
                .next()
                .map(|(_, f)| f.first_seen + self.deadline),
        }
    }

    /// Frames ready to decode and frames given up, in order.
    pub fn poll(&mut self, now: Instant) -> Vec<VideoOut> {
        let mut out = Vec::new();
        let mut lost: Option<(u32, u32)> = None;
        let flush = |lost: &mut Option<(u32, u32)>, out: &mut Vec<VideoOut>| {
            if let Some((first, last)) = lost.take() {
                out.push(VideoOut::Lost { first, last });
            }
        };
        while let Some((&n, _)) = self.frames.first_key_value() {
            if n < self.next {
                self.frames.pop_first();
                continue;
            }
            let ready = n == self.next && self.frames[&n].complete;
            if ready {
                flush(&mut lost, &mut out);
                let f = self.frames.pop_first().unwrap().1;
                self.stats.frames += 1;
                out.push(VideoOut::Frame(Frame {
                    frame: n,
                    ps5_index: f.ps5_index,
                    flags: f.flags,
                    data: f.assemble(),
                }));
                self.next = n.wrapping_add(1);
                continue;
            }
            let overfull = self.frames.len() > MAX_PENDING;
            // A run of frames nothing of arrived is an outage, not a loss
            // worth repairing: skip to what came after it.
            let outage = n.wrapping_sub(self.next) as usize > MAX_REPAIR_GAP;
            let expired = outage || self.due(self.next).is_some_and(|due| now >= due);
            if !(expired || overfull) {
                break;
            }
            let n = self.next;
            self.frames.remove(&n);
            self.stats.lost_frames += 1;
            lost = Some(match lost {
                Some((first, _)) => (first, n),
                None => (n, n),
            });
            self.next = n.wrapping_add(1);
        }
        flush(&mut lost, &mut out);
        out
    }

    /// When `poll` may next have something: the deadline of the frame it's
    /// waiting for.
    pub fn next_due(&self) -> Option<Instant> {
        self.due(self.next)
    }

    /// Repairs worth asking for now: blocks that came up short after the
    /// sender moved on, and frames nothing of arrived, as long as an answer
    /// can still beat the frame's deadline. Asked again at most once a round
    /// trip.
    pub fn nacks(&mut self, now: Instant, max: usize) -> Vec<Nack> {
        let mut out = Vec::new();
        let rtt = self.rtt;
        let Some(&newest) = self.frames.keys().next_back() else {
            return out;
        };
        let resend_after = (rtt * 3 / 2).max(MIN_RESEND);
        let again = |at: Option<Instant>| {
            at.is_none_or(|at| now.saturating_duration_since(at) >= resend_after)
        };
        let mut n = self.next;
        while n <= newest && out.len() < max {
            let in_time = self.due(n).is_some_and(|due| now + rtt < due);
            if !self.frames.contains_key(&n) {
                // Nothing of it arrived, yet a later frame did. Only worth
                // it for a frame or few: a longer run is an outage.
                let (&later, later_f) = self.frames.range(n..).next().unwrap();
                let gap = later.wrapping_sub(n) as usize;
                if in_time && gap <= MAX_REPAIR_GAP {
                    out.push(Nack {
                        frame: n,
                        block: WHOLE_FRAME,
                        have: 0,
                    });
                    // A placeholder, so the request isn't repeated each tick.
                    let first_seen = later_f.first_seen;
                    self.frames.insert(
                        n,
                        FrameAsm {
                            ps5_index: 0,
                            flags: 0,
                            frame_len: 0,
                            shard_len: 0,
                            blocks: Vec::new(),
                            first_seen,
                            last_seen: now,
                            whole_nacked: Some(now),
                            whole_nacks: 1,
                            complete: false,
                        },
                    );
                }
                n = n.wrapping_add(1);
                continue;
            }
            let f = self.frames.get_mut(&n).unwrap();
            if f.complete || !in_time {
                n = n.wrapping_add(1);
                continue;
            }
            if f.blocks.is_empty() {
                // A placeholder: ask again if the first ask went nowhere.
                if f.whole_nacks < MAX_ASKS && again(f.whole_nacked) {
                    f.whole_nacked = Some(now);
                    f.whole_nacks += 1;
                    out.push(Nack {
                        frame: n,
                        block: WHOLE_FRAME,
                        have: 0,
                    });
                }
                n = n.wrapping_add(1);
                continue;
            }
            // The sender is done with the frame once a later one started, or
            // nothing came for a while; until then shards may be in flight.
            let quiet = now.saturating_duration_since(f.last_seen);
            let sender_done = n != newest || quiet >= TAIL_WAIT;
            if sender_done && quiet >= REORDER_WAIT {
                let whole_again = f.whole_nacks < MAX_ASKS && again(f.whole_nacked);
                let mut asked_whole = false;
                for (b, blk) in f.blocks.iter_mut().enumerate() {
                    if out.len() >= max {
                        break;
                    }
                    match blk {
                        Some(blk) if blk.done => {}
                        Some(blk) => {
                            if blk.nacks < MAX_ASKS && again(blk.nacked) {
                                blk.nacked = Some(now);
                                blk.nacks += 1;
                                out.push(Nack {
                                    frame: n,
                                    block: b as u8,
                                    have: blk.have.min(255) as u8,
                                });
                            }
                        }
                        // A whole block missing: ask for all of it.
                        None if whole_again => {
                            asked_whole = true;
                            out.push(Nack {
                                frame: n,
                                block: b as u8,
                                have: 0,
                            });
                        }
                        None => {}
                    }
                }
                if asked_whole {
                    f.whole_nacked = Some(now);
                    f.whole_nacks += 1;
                }
            }
            n = n.wrapping_add(1);
        }
        self.stats.nacks += out.len() as u64;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::parse;
    use crate::wire::{Header, Kind, Writer};

    fn frame_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// Sends shards through the wire format, as the real thing does.
    fn deliver(rx: &mut VideoReceiver, shards: &[Shard], now: Instant) {
        let mut w = Writer::default();
        for s in shards {
            let h = Header {
                kind: Kind::Video,
                session: 1,
                seq: 0,
                time_us: 0,
            };
            let bytes = w.write(h, &s.body()).to_vec();
            let Body::Video(v) = parse(&bytes).unwrap().body else {
                panic!()
            };
            rx.put(&v, now);
        }
    }

    #[test]
    fn layouts_are_even_and_bounded() {
        let l = Layout::of(200);
        assert_eq!((l.shards, l.shard_len, l.blocks), (1, 200, 1));
        let l = Layout::of(SHARD_LEN + 1);
        assert_eq!((l.shards, l.blocks), (2, 1));
        assert_eq!(l.shard_len, (SHARD_LEN + 1).div_ceil(2));
        let l = Layout::of(SHARD_LEN * 130);
        assert_eq!((l.shards, l.blocks), (130, 3));
        let ks: Vec<_> = (0..3).map(|b| l.block(b)).collect();
        assert_eq!(ks, vec![(0, 44), (44, 43), (87, 43)]);
        assert_eq!(Layout::of(0).shards, 1);
    }

    #[test]
    fn frames_come_through_whole_and_in_order() {
        let t = Instant::now();
        let mut tx = VideoSender::new(0.2);
        let mut rx = VideoReceiver::new(Duration::from_millis(50));
        let frames: Vec<Vec<u8>> = [10, 5000, 200_000, 1]
            .iter()
            .enumerate()
            .map(|(i, &len)| frame_bytes(len, i as u8))
            .collect();
        for (i, f) in frames.iter().enumerate() {
            let flags = if i == 2 { FRAME_KEY } else { 0 };
            let shards = tx.frame(f, 100 + i as u16, flags, t);
            deliver(&mut rx, &shards, t);
        }
        let out = rx.poll(t);
        assert_eq!(out.len(), 4);
        for (i, o) in out.iter().enumerate() {
            let VideoOut::Frame(f) = o else {
                panic!("{o:?}")
            };
            assert_eq!(f.frame, i as u32);
            assert_eq!(f.ps5_index, 100 + i as u16);
            assert_eq!(f.data, frames[i]);
        }
        assert_eq!(rx.stats().fec_blocks, 0);
    }

    #[test]
    fn parity_covers_losses_without_asking() {
        let t = Instant::now();
        let mut tx = VideoSender::new(0.25);
        let mut rx = VideoReceiver::new(Duration::from_millis(50));
        let data = frame_bytes(40 * SHARD_LEN, 3);
        let mut shards = tx.frame(&data, 7, 0, t);
        // 40 data + 10 parity; lose 10 of them, data and parity alike.
        assert_eq!(shards.len(), 50);
        for i in (0..50).step_by(5) {
            shards[i].data.clear();
        }
        shards.retain(|s| !s.data.is_empty());
        deliver(&mut rx, &shards, t);
        let out = rx.poll(t);
        assert_eq!(
            out,
            vec![VideoOut::Frame(Frame {
                frame: 0,
                ps5_index: 7,
                flags: 0,
                data
            })]
        );
        assert_eq!(rx.stats().fec_blocks, 1);
        assert!(rx.nacks(t, 10).is_empty());
    }

    #[test]
    fn a_short_block_is_repaired_on_request() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.1);
        let mut rx = VideoReceiver::new(ms(100));
        rx.set_rtt(ms(20));
        let data = frame_bytes(20 * SHARD_LEN, 1);
        let shards = tx.frame(&data, 1, 0, t);
        // 20 data + 2 parity; 5 lost.
        deliver(&mut rx, &shards[5..], t);
        let next = tx.frame(&frame_bytes(100, 2), 2, 0, t + ms(16));
        deliver(&mut rx, &next, t + ms(16));
        assert_eq!(rx.poll(t + ms(20)), vec![]);
        let nacks = rx.nacks(t + ms(20), 10);
        assert_eq!(
            nacks,
            vec![Nack {
                frame: 0,
                block: 0,
                have: 17
            }]
        );
        // Asked once a round trip, not every tick.
        assert!(rx.nacks(t + ms(25), 10).is_empty());
        let repair = tx.repair(nacks[0], ms(10), t + ms(30));
        assert_eq!(repair.len(), 3 + 1);
        assert!(repair.iter().all(|s| s.repair && s.index >= 22));
        // A repeat request while the repair is in flight gets nothing.
        assert!(tx.repair(nacks[0], ms(10), t + ms(31)).is_empty());
        deliver(&mut rx, &repair, t + ms(40));
        let out = rx.poll(t + ms(40));
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0],
            VideoOut::Frame(Frame {
                frame: 0,
                ps5_index: 1,
                flags: 0,
                data
            })
        );
        assert_eq!(rx.stats().repaired_blocks, 1);
    }

    #[test]
    fn a_frame_missing_entirely_is_asked_for_then_given_up() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.1);
        let mut rx = VideoReceiver::new(ms(40));
        rx.set_rtt(ms(10));
        let _lost = tx.frame(&frame_bytes(3000, 0), 0, 0, t);
        let second = tx.frame(&frame_bytes(3000, 1), 1, 0, t + ms(16));
        deliver(&mut rx, &second, t + ms(16));
        assert_eq!(
            rx.nacks(t + ms(17), 10),
            vec![Nack {
                frame: 0,
                block: WHOLE_FRAME,
                have: 0
            }]
        );
        // The repair would be too late now: no more asking.
        assert!(rx.nacks(t + ms(48), 10).is_empty());
        // At the deadline (the second frame's first shard + 40 ms) it's lost,
        // and the frame after it comes out.
        assert!(rx.poll(t + ms(55)).is_empty());
        let out = rx.poll(t + ms(56));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], VideoOut::Lost { first: 0, last: 0 });
        let VideoOut::Frame(f) = &out[1] else {
            panic!()
        };
        assert_eq!(f.frame, 1);
        assert_eq!(rx.stats().lost_frames, 1);
    }

    #[test]
    fn whole_frame_repair_rebuilds_it() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.0);
        let mut rx = VideoReceiver::new(ms(100));
        rx.set_rtt(ms(10));
        let data = frame_bytes(130 * SHARD_LEN - 7, 9);
        let _lost = tx.frame(&data, 0, FRAME_KEY, t);
        let second = tx.frame(&frame_bytes(10, 1), 1, 0, t);
        deliver(&mut rx, &second, t);
        let nacks = rx.nacks(t + ms(1), 10);
        assert_eq!(nacks.len(), 1);
        let repair = tx.repair(nacks[0], ms(5), t + ms(2));
        // Parity only, as many as data shards in each block (no margin at 0).
        assert_eq!(repair.len(), 130);
        deliver(&mut rx, &repair, t + ms(10));
        let out = rx.poll(t + ms(10));
        assert_eq!(out.len(), 2);
        let VideoOut::Frame(f) = &out[0] else {
            panic!()
        };
        assert_eq!(f.data, data);
        assert_eq!(f.flags, FRAME_KEY);
    }

    #[test]
    fn the_newest_frame_is_left_alone_while_it_may_still_be_coming() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.0);
        let mut rx = VideoReceiver::new(ms(200));
        rx.set_rtt(ms(1));
        let shards = tx.frame(&frame_bytes(10 * SHARD_LEN, 0), 0, 0, t);
        // Half of it so far: the rest may be queued at the sender.
        deliver(&mut rx, &shards[..5], t);
        assert!(rx.nacks(t + ms(10), 10).is_empty());
        // Nothing for a good while and nothing after it: its tail is lost.
        assert_eq!(
            rx.nacks(t + TAIL_WAIT, 10),
            vec![Nack {
                frame: 0,
                block: 0,
                have: 5
            }]
        );
    }

    #[test]
    fn asks_are_spaced_and_capped() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.0);
        let mut rx = VideoReceiver::new(ms(1000));
        rx.set_rtt(ms(1));
        let shards = tx.frame(&frame_bytes(10 * SHARD_LEN, 0), 0, 0, t);
        deliver(&mut rx, &shards[..5], t);
        deliver(&mut rx, &tx.frame(&[1], 1, 0, t), t);
        let mut asks = Vec::new();
        for i in 0..200 {
            let at = t + ms(5 + i);
            if !rx.nacks(at, 10).is_empty() {
                asks.push(at - t);
            }
        }
        // However short the round trip, not more often than MIN_RESEND,
        // and not forever.
        assert_eq!(asks, vec![ms(5), ms(25), ms(45)]);
    }

    #[test]
    fn a_forgotten_frame_is_not_repaired() {
        let t = Instant::now();
        let mut tx = VideoSender::new(0.0);
        tx.frame(&frame_bytes(3000, 0), 0, 0, t);
        tx.frame(&frame_bytes(3000, 1), 1, 0, t);
        tx.forget(0);
        let whole = |frame| Nack {
            frame,
            block: WHOLE_FRAME,
            have: 0,
        };
        assert!(tx.repair(whole(0), Duration::ZERO, t).is_empty());
        assert_eq!(tx.ps5_index(0), None);
        assert!(!tx.repair(whole(1), Duration::ZERO, t).is_empty());
        assert_eq!(tx.stats().repairs_too_late, 1);
    }

    #[test]
    fn keyframes_are_waited_for_longer() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = VideoSender::new(0.0);
        let mut rx = VideoReceiver::new(ms(50));
        let key = frame_bytes(100 * SHARD_LEN, 0);
        let shards = tx.frame(&key, 0, FRAME_KEY, t);
        // A slow way: half of it now, the rest 120 ms later.
        deliver(&mut rx, &shards[..50], t);
        assert!(rx.poll(t + ms(120)).is_empty());
        deliver(&mut rx, &shards[50..], t + ms(120));
        let out = rx.poll(t + ms(120));
        assert_eq!(out.len(), 1);
        let VideoOut::Frame(f) = &out[0] else {
            panic!()
        };
        assert_eq!(f.data, key);
    }

    #[test]
    fn late_and_duplicate_shards_are_ignored() {
        let t = Instant::now();
        let mut tx = VideoSender::new(0.5);
        let mut rx = VideoReceiver::new(Duration::from_millis(30));
        let shards = tx.frame(&frame_bytes(5000, 0), 0, 0, t);
        deliver(&mut rx, &shards, t);
        deliver(&mut rx, &shards[..1], t);
        assert_eq!(rx.poll(t).len(), 1);
        deliver(&mut rx, &shards, t);
        let s = rx.stats();
        assert_eq!(s.late_shards, shards.len() as u64);
        assert!(s.duplicate_shards >= 1);
    }

    #[test]
    fn repairs_run_out_of_parity_rows_gracefully() {
        let t = Instant::now();
        let mut tx = VideoSender::new(0.0);
        let data = frame_bytes(64 * SHARD_LEN, 0);
        tx.frame(&data, 0, 0, t);
        let nack = Nack {
            frame: 0,
            block: 0,
            have: 0,
        };
        let mut all = Vec::new();
        for i in 0..4 {
            all.extend(tx.repair(nack, Duration::ZERO, t + Duration::from_millis(i)));
        }
        // 256 - 64 = 192 parity rows, then data shards again.
        assert_eq!(all.len(), 256);
        assert!(all[..192].iter().all(|s| s.index >= 64));
        assert!(all[192..].iter().all(|s| s.index < 64));
        let mut rx = VideoReceiver::new(Duration::from_millis(30));
        deliver(&mut rx, &all[180..], t);
        let out = rx.poll(t);
        let VideoOut::Frame(f) = &out[0] else {
            panic!()
        };
        assert_eq!(f.data, data);
    }
}
