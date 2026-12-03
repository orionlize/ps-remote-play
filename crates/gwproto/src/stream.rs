// SPDX-License-Identifier: AGPL-3.0-only
//! The small channels next to video: audio (each datagram repeats the
//! frames before it), controller input (each datagram repeats the states
//! before it; the receiver applies every state it hasn't, in order, so a
//! quick tap survives a lost datagram), and reliable ordered messages
//! (resent until acknowledged).

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::wire::{AUDIO_ROOM, INPUT_HISTORY, MAX_MSG, PadState, seq_after};

/// Audio frames each datagram carries: the newest and the two before it.
pub const AUDIO_REDUNDANCY: usize = 3;

#[derive(Default)]
pub struct AudioSender {
    seq: u32,
    recent: VecDeque<Vec<u8>>,
}

impl AudioSender {
    /// Takes one Opus frame; returns the sequence number and the frames to
    /// send (newest first).
    pub fn frame(&mut self, opus: &[u8]) -> (u32, Vec<&[u8]>) {
        self.seq = self.seq.wrapping_add(1);
        self.recent.push_front(opus.to_vec());
        self.recent.truncate(AUDIO_REDUNDANCY);
        let mut room = AUDIO_ROOM;
        let mut frames = Vec::new();
        for f in &self.recent {
            if f.len() + 2 > room {
                break;
            }
            room -= f.len() + 2;
            frames.push(f.as_slice());
        }
        (self.seq, frames)
    }
}

#[derive(Default)]
pub struct AudioReceiver {
    last: Option<u32>,
    pub lost: u64,
}

impl AudioReceiver {
    /// The frames of one datagram that haven't been played, oldest first.
    /// Frames older than the last played are too late and dropped.
    pub fn put<'a>(&mut self, seq: u32, frames: &[&'a [u8]]) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        for (age, f) in frames.iter().enumerate().rev() {
            let s = seq.wrapping_sub(age as u32);
            if self.last.is_none_or(|last| seq_after(s, last)) {
                if let Some(last) = self.last {
                    let gap = s.wrapping_sub(last).wrapping_sub(1);
                    self.lost += u64::from(gap);
                }
                self.last = Some(s);
                out.push(*f);
            }
        }
        out
    }
}

/// Input from the client: a new state goes out at once and again in the
/// next few datagrams; with no change, the current state goes out every
/// `HEARTBEAT` so the gateway knows the client is there.
pub struct InputSender {
    seq: u32,
    history: VecDeque<(u32, PadState)>,
    last_sent: Option<Instant>,
    /// Datagrams still to repeat the newest change in.
    repeats: u8,
}

pub const INPUT_HEARTBEAT: Duration = Duration::from_millis(50);
/// A change is sent again this often, `INPUT_REPEATS` times.
pub const INPUT_REPEAT_EVERY: Duration = Duration::from_millis(8);
pub const INPUT_REPEATS: u8 = 2;

impl Default for InputSender {
    fn default() -> Self {
        InputSender {
            seq: 0,
            history: VecDeque::new(),
            last_sent: None,
            repeats: 0,
        }
    }
}

impl InputSender {
    pub fn current(&self) -> PadState {
        self.history.front().map(|&(_, s)| s).unwrap_or_default()
    }

    /// A new state; true if it changed (send now).
    pub fn set(&mut self, state: PadState) -> bool {
        if self.current() == state {
            return false;
        }
        self.seq = self.seq.wrapping_add(1);
        self.history.push_front((self.seq, state));
        self.history.truncate(INPUT_HISTORY);
        self.repeats = INPUT_REPEATS;
        true
    }

    /// Whether a datagram is due: a change not yet repeated enough, or the
    /// heartbeat.
    pub fn due(&self, now: Instant) -> bool {
        let Some(last) = self.last_sent else {
            return true;
        };
        let since = now.saturating_duration_since(last);
        (self.repeats > 0 && since >= INPUT_REPEAT_EVERY) || since >= INPUT_HEARTBEAT
    }

    /// When the next datagram is due.
    pub fn next_due(&self) -> Instant {
        let Some(last) = self.last_sent else {
            return Instant::now();
        };
        last + if self.repeats > 0 {
            INPUT_REPEAT_EVERY
        } else {
            INPUT_HEARTBEAT
        }
    }

    /// What to put in the datagram being sent: the newest sequence number
    /// and states, newest first.
    pub fn datagram(&mut self, now: Instant, fresh: bool) -> (u32, Vec<PadState>) {
        if !fresh {
            self.repeats = self.repeats.saturating_sub(1);
        }
        self.last_sent = Some(now);
        if self.history.is_empty() {
            return (self.seq, vec![PadState::IDLE]);
        }
        (self.seq, self.history.iter().map(|&(_, s)| s).collect())
    }
}

#[derive(Default)]
pub struct InputReceiver {
    applied: Option<u32>,
}

impl InputReceiver {
    /// States not applied yet, oldest first.
    pub fn put(&mut self, seq: u32, states: &[PadState]) -> Vec<PadState> {
        let mut out = Vec::new();
        for (age, s) in states.iter().enumerate().rev() {
            let n = seq.wrapping_sub(age as u32);
            if self.applied.is_none_or(|a| seq_after(n, a)) {
                self.applied = Some(n);
                out.push(*s);
            }
        }
        out
    }

    /// Forget what was applied: a new client numbers from the start.
    pub fn reset(&mut self) {
        self.applied = None;
    }
}

/// Reliable, ordered messages one way. Unacknowledged ones go out again
/// every `resend` (about a round trip).
#[derive(Default)]
pub struct MsgSender {
    next: u32,
    unacked: VecDeque<(u32, Vec<u8>, Option<Instant>)>,
}

impl MsgSender {
    /// Queues a message; it goes out on the next `due`.
    pub fn push(&mut self, payload: Vec<u8>) {
        assert!(
            payload.len() <= MAX_MSG,
            "message of {} bytes",
            payload.len()
        );
        self.unacked.push_back((self.next, payload, None));
        self.next = self.next.wrapping_add(1);
    }

    pub fn ack(&mut self, next: u32) {
        while self
            .unacked
            .front()
            .is_some_and(|&(seq, _, _)| seq_after(next, seq))
        {
            self.unacked.pop_front();
        }
    }

    /// Messages to (re)send now, with their sequence numbers.
    pub fn due(&mut self, now: Instant, resend: Duration) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        for (seq, payload, sent) in &mut self.unacked {
            if sent.is_none_or(|at| now.saturating_duration_since(at) >= resend) {
                *sent = Some(now);
                out.push((*seq, payload.clone()));
            }
        }
        out
    }

    pub fn next_due(&self, resend: Duration) -> Option<Instant> {
        self.unacked
            .iter()
            .map(|(_, _, sent)| sent.map_or_else(Instant::now, |at| at + resend))
            .min()
    }

    pub fn pending(&self) -> usize {
        self.unacked.len()
    }
}

#[derive(Default)]
pub struct MsgReceiver {
    next: u32,
    early: BTreeMap<u32, Vec<u8>>,
}

impl MsgReceiver {
    /// Takes a message; returns those now deliverable in order, and the
    /// acknowledgement to send.
    pub fn put(&mut self, seq: u32, payload: &[u8]) -> (Vec<Vec<u8>>, u32) {
        let mut out = Vec::new();
        if seq == self.next {
            out.push(payload.to_vec());
            self.next = self.next.wrapping_add(1);
            while let Some(p) = self.early.remove(&self.next) {
                out.push(p);
                self.next = self.next.wrapping_add(1);
            }
        } else if seq_after(seq, self.next) && self.early.len() < 1024 {
            self.early.insert(seq, payload.to_vec());
        }
        (out, self.next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_repeats_cover_a_lost_datagram() {
        let mut tx = AudioSender::default();
        let mut rx = AudioReceiver::default();
        let (s1, f1) = tx.frame(b"a");
        assert_eq!(rx.put(s1, &f1), vec![b"a"]);
        let _lost = tx.frame(b"b");
        let (s3, f3) = tx.frame(b"c");
        assert_eq!(f3, vec![b"c" as &[u8], b"b", b"a"]);
        let f3: Vec<Vec<u8>> = f3.iter().map(|f| f.to_vec()).collect();
        let f3: Vec<&[u8]> = f3.iter().map(Vec::as_slice).collect();
        assert_eq!(rx.put(s3, &f3), vec![b"b" as &[u8], b"c"]);
        assert_eq!(rx.lost, 0);
        // Four in a row lost: one frame is gone for good.
        for x in [b"d", b"e", b"f", b"g"] {
            tx.frame(x);
        }
        let (s, f) = tx.frame(b"h");
        assert_eq!(rx.put(s, &f), vec![b"f" as &[u8], b"g", b"h"]);
        assert_eq!(rx.lost, 2);
        // A stale datagram plays nothing.
        assert!(rx.put(s3, &f3).is_empty());
    }

    #[test]
    fn a_tap_survives_a_lost_datagram() {
        let t = Instant::now();
        let mut tx = InputSender::default();
        let mut rx = InputReceiver::default();
        let press = PadState {
            buttons: 1,
            ..PadState::IDLE
        };
        assert!(tx.set(press));
        assert!(!tx.set(press));
        let _lost = tx.datagram(t, true);
        assert!(tx.set(PadState::IDLE));
        let (seq, states) = tx.datagram(t, true);
        assert_eq!(rx.put(seq, &states), vec![press, PadState::IDLE]);
        assert!(rx.put(seq, &states).is_empty());
    }

    #[test]
    fn input_goes_out_on_change_repeated_then_on_heartbeat() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = InputSender::default();
        assert!(tx.due(t));
        tx.datagram(t, false);
        assert!(!tx.due(t + ms(10)));
        assert!(tx.due(t + INPUT_HEARTBEAT));
        tx.set(PadState {
            buttons: 2,
            ..PadState::IDLE
        });
        tx.datagram(t + ms(60), true);
        assert!(!tx.due(t + ms(61)));
        assert!(tx.due(t + ms(68)));
        tx.datagram(t + ms(68), false);
        tx.datagram(t + ms(76), false);
        assert!(!tx.due(t + ms(90)));
    }

    #[test]
    fn messages_arrive_once_and_in_order() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut tx = MsgSender::default();
        let mut rx = MsgReceiver::default();
        tx.push(b"one".to_vec());
        tx.push(b"two".to_vec());
        let first = tx.due(t, ms(50));
        assert_eq!(first.len(), 2);
        // "one" is lost; "two" waits for it.
        let (out, ack) = rx.put(first[1].0, &first[1].1);
        assert!(out.is_empty());
        tx.ack(ack);
        assert_eq!(tx.pending(), 2);
        assert!(tx.due(t + ms(10), ms(50)).is_empty());
        let again = tx.due(t + ms(50), ms(50));
        let (out, ack) = rx.put(again[0].0, &again[0].1);
        assert_eq!(out, vec![b"one".to_vec(), b"two".to_vec()]);
        tx.ack(ack);
        assert_eq!(tx.pending(), 0);
        // A duplicate is dropped.
        let (out, _) = rx.put(again[1].0, &again[1].1);
        assert!(out.is_empty());
    }
}
