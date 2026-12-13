//! Video frame fragmentation and low-latency reassembly.
//!
//! An encoded frame (one access unit) is split into datagrams that each fit into one
//! WireGuard packet. The reassembler never waits for stale data: as soon as a newer
//! frame is complete, every older unfinished frame is declared lost, and non-keyframes
//! are skipped until the next keyframe so the decoder never shows smeared images.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::MAX_DATAGRAM;
use crate::message::{DecodeError, Kind};

const FLAG_KEYFRAME: u8 = 0b0000_0001;

/// kind(1) flags(1) reserved(1)... see `encode` for the exact layout.
pub const HEADER_LEN: usize = 1 + 1 + 4 + 2 + 2 + 8;

/// Largest piece of frame data carried by one fragment.
pub const MAX_FRAGMENT_PAYLOAD: usize = MAX_DATAGRAM - HEADER_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFragment {
    pub frame_id: u32,
    pub keyframe: bool,
    pub index: u16,
    pub count: u16,
    /// Capture timestamp on the host clock, microseconds.
    pub pts_us: u64,
    pub payload: Bytes,
}

impl VideoFragment {
    pub fn encode(&self) -> Bytes {
        let mut out = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        out.put_u8(Kind::Video as u8);
        out.put_u8(if self.keyframe { FLAG_KEYFRAME } else { 0 });
        out.put_u32(self.frame_id);
        out.put_u16(self.index);
        out.put_u16(self.count);
        out.put_u64(self.pts_us);
        out.extend_from_slice(&self.payload);
        out.freeze()
    }

    pub fn decode(mut buf: Bytes) -> Result<Self, DecodeError> {
        if buf.len() < HEADER_LEN {
            return Err(DecodeError::Truncated);
        }
        let _kind = buf.get_u8();
        let flags = buf.get_u8();
        let frame_id = buf.get_u32();
        let index = buf.get_u16();
        let count = buf.get_u16();
        let pts_us = buf.get_u64();
        if count == 0 || index >= count {
            return Err(DecodeError::Truncated);
        }
        Ok(Self {
            frame_id,
            keyframe: flags & FLAG_KEYFRAME != 0,
            index,
            count,
            pts_us,
            payload: buf,
        })
    }
}

/// Splits encoded frames into fragments.
#[derive(Debug, Default)]
pub struct Fragmenter {
    next_frame_id: u32,
}

impl Fragmenter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fragment one encoded frame. Returns the frame id and the encoded datagrams.
    pub fn fragment(&mut self, data: &Bytes, keyframe: bool, pts_us: u64) -> (u32, Vec<Bytes>) {
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);

        let count = data.len().div_ceil(MAX_FRAGMENT_PAYLOAD).max(1);
        assert!(
            count <= u16::MAX as usize,
            "frame too large: {} bytes",
            data.len()
        );
        let datagrams = (0..count)
            .map(|i| {
                let start = i * MAX_FRAGMENT_PAYLOAD;
                let end = (start + MAX_FRAGMENT_PAYLOAD).min(data.len());
                VideoFragment {
                    frame_id,
                    keyframe,
                    index: i as u16,
                    count: count as u16,
                    pts_us,
                    payload: data.slice(start..end),
                }
                .encode()
            })
            .collect();
        (frame_id, datagrams)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub keyframe: bool,
    pub pts_us: u64,
    pub data: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassemblyEvent {
    /// A complete frame ready for the decoder.
    Frame(ReassembledFrame),
    /// Data was lost; the viewer should ask the host for a keyframe.
    /// Emitted once per loss episode, not once per lost frame.
    NeedKeyframe,
}

struct Partial {
    keyframe: bool,
    pts_us: u64,
    chunks: Vec<Option<Bytes>>,
    received: usize,
    first_seen: Instant,
}

/// Low-latency frame reassembler.
pub struct Reassembler {
    partials: BTreeMap<u32, Partial>,
    last_delivered: Option<u32>,
    awaiting_keyframe: bool,
    timeout: Duration,
    pub stats: ReassemblyStats,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReassemblyStats {
    pub frames: u32,
    pub lost: u32,
    pub skipped: u32,
}

/// `a` is newer than `b`, tolerant of u32 wrap-around.
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new(Duration::from_millis(100))
    }
}

impl Reassembler {
    /// `timeout`: how long an incomplete frame may wait before it is declared lost.
    pub fn new(timeout: Duration) -> Self {
        Self {
            partials: BTreeMap::new(),
            last_delivered: None,
            // Until the first keyframe arrives, P-frames are useless.
            awaiting_keyframe: true,
            timeout,
            stats: ReassemblyStats::default(),
        }
    }

    pub fn push(&mut self, frag: VideoFragment, now: Instant, out: &mut Vec<ReassemblyEvent>) {
        if let Some(last) = self.last_delivered
            && !newer(frag.frame_id, last)
        {
            return; // late or duplicate
        }
        let p = self
            .partials
            .entry(frag.frame_id)
            .or_insert_with(|| Partial {
                keyframe: frag.keyframe,
                pts_us: frag.pts_us,
                chunks: vec![None; frag.count as usize],
                received: 0,
                first_seen: now,
            });
        if p.chunks.len() != frag.count as usize {
            return; // inconsistent header, ignore
        }
        let slot = &mut p.chunks[frag.index as usize];
        if slot.is_none() {
            *slot = Some(frag.payload);
            p.received += 1;
        }
        if p.received < p.chunks.len() {
            return;
        }

        let p = self.partials.remove(&frag.frame_id).expect("present");
        let frame_id = frag.frame_id;

        // Anything older that is still incomplete will never be useful now.
        let had_gap = match self.last_delivered {
            Some(last) => frame_id != last.wrapping_add(1),
            None => false,
        };
        let stale: Vec<u32> = self
            .partials
            .keys()
            .copied()
            .filter(|&id| newer(frame_id, id))
            .collect();
        for id in &stale {
            self.partials.remove(id);
        }
        if had_gap || !stale.is_empty() {
            let gap = self
                .last_delivered
                .map(|l| frame_id.wrapping_sub(l).wrapping_sub(1))
                .unwrap_or(0);
            self.stats.lost += gap.max(stale.len() as u32);
            self.mark_loss(out);
        }
        self.last_delivered = Some(frame_id);

        if self.awaiting_keyframe && !p.keyframe {
            self.stats.skipped += 1;
            return;
        }
        if p.keyframe {
            self.awaiting_keyframe = false;
        }

        let len = p
            .chunks
            .iter()
            .map(|c| c.as_ref().map_or(0, Bytes::len))
            .sum();
        let mut data = BytesMut::with_capacity(len);
        for c in p.chunks.into_iter().flatten() {
            data.extend_from_slice(&c);
        }
        self.stats.frames += 1;
        out.push(ReassemblyEvent::Frame(ReassembledFrame {
            frame_id,
            keyframe: p.keyframe,
            pts_us: p.pts_us,
            data: data.freeze(),
        }));
    }

    /// Call periodically (e.g. every 10 ms) to expire frames that will never complete.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<ReassemblyEvent>) {
        let timeout = self.timeout;
        let before = self.partials.len();
        self.partials
            .retain(|_, p| now.duration_since(p.first_seen) < timeout);
        let expired = before - self.partials.len();
        if expired > 0 {
            self.stats.lost += expired as u32;
            self.mark_loss(out);
        }
    }

    fn mark_loss(&mut self, out: &mut Vec<ReassemblyEvent>) {
        if !self.awaiting_keyframe {
            self.awaiting_keyframe = true;
            out.push(ReassemblyEvent::NeedKeyframe);
        }
    }

    /// True while the reassembler drops frames because it waits for a keyframe.
    pub fn awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(len: usize, seed: u8) -> Bytes {
        Bytes::from(
            (0..len)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
                .collect::<Vec<_>>(),
        )
    }

    fn decode_all(dgrams: Vec<Bytes>) -> Vec<VideoFragment> {
        dgrams
            .into_iter()
            .map(|d| VideoFragment::decode(d).unwrap())
            .collect()
    }

    fn frames(ev: &[ReassemblyEvent]) -> Vec<u32> {
        ev.iter()
            .filter_map(|e| match e {
                ReassemblyEvent::Frame(f) => Some(f.frame_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fragments_fit_into_datagram() {
        let mut f = Fragmenter::new();
        let (_, d) = f.fragment(&frame(100_000, 1), true, 0);
        assert!(d.iter().all(|d| d.len() <= MAX_DATAGRAM));
        assert_eq!(d.len(), 100_000usize.div_ceil(MAX_FRAGMENT_PAYLOAD));
    }

    #[test]
    fn reassembles_out_of_order_fragments() {
        let mut f = Fragmenter::new();
        let data = frame(50_000, 3);
        let (_, d) = f.fragment(&data, true, 42);
        let mut frags = decode_all(d);
        frags.reverse();
        let mut r = Reassembler::default();
        let mut out = vec![];
        let now = Instant::now();
        for fr in frags {
            r.push(fr, now, &mut out);
        }
        assert_eq!(out.len(), 1);
        let ReassemblyEvent::Frame(got) = &out[0] else {
            panic!()
        };
        assert_eq!(got.data, data);
        assert_eq!(got.pts_us, 42);
        assert!(got.keyframe);
    }

    #[test]
    fn skips_p_frames_until_first_keyframe() {
        let mut f = Fragmenter::new();
        let mut r = Reassembler::default();
        let mut out = vec![];
        let now = Instant::now();
        let (_, p) = f.fragment(&frame(10, 0), false, 0);
        let (_, k) = f.fragment(&frame(10, 1), true, 0);
        let (_, p2) = f.fragment(&frame(10, 2), false, 0);
        for fr in decode_all(p)
            .into_iter()
            .chain(decode_all(k))
            .chain(decode_all(p2))
        {
            r.push(fr, now, &mut out);
        }
        assert_eq!(frames(&out), vec![1, 2]);
    }

    #[test]
    fn loss_requests_keyframe_once_and_skips_until_keyframe() {
        let mut f = Fragmenter::new();
        let mut r = Reassembler::default();
        let mut out = vec![];
        let now = Instant::now();
        let feed = |r: &mut Reassembler, out: &mut Vec<_>, d: Vec<Bytes>, drop_first: bool| {
            for (i, fr) in decode_all(d).into_iter().enumerate() {
                if drop_first && i == 0 {
                    continue;
                }
                r.push(fr, now, out);
            }
        };
        let big = frame(5_000, 0);
        let (_, k0) = f.fragment(&big, true, 0); // 0 ok
        let (_, p1) = f.fragment(&big, false, 0); // 1 loses a fragment
        let (_, p2) = f.fragment(&big, false, 0); // 2 complete -> 1 declared lost
        let (_, p3) = f.fragment(&big, false, 0); // 3 skipped
        let (_, k4) = f.fragment(&big, true, 0); // 4 keyframe, delivered
        let (_, p5) = f.fragment(&big, false, 0); // 5 delivered
        feed(&mut r, &mut out, k0, false);
        feed(&mut r, &mut out, p1, true);
        feed(&mut r, &mut out, p2, false);
        feed(&mut r, &mut out, p3, false);
        feed(&mut r, &mut out, k4, false);
        feed(&mut r, &mut out, p5, false);
        assert_eq!(frames(&out), vec![0, 4, 5]);
        assert_eq!(
            out.iter()
                .filter(|e| **e == ReassemblyEvent::NeedKeyframe)
                .count(),
            1
        );
        assert_eq!(r.stats.lost, 1);
    }

    #[test]
    fn timeout_expires_incomplete_frames() {
        let mut f = Fragmenter::new();
        let mut r = Reassembler::new(Duration::from_millis(50));
        let mut out = vec![];
        let t0 = Instant::now();
        let (_, k) = f.fragment(&frame(10, 0), true, 0);
        for fr in decode_all(k) {
            r.push(fr, t0, &mut out);
        }
        let (_, p) = f.fragment(&frame(5_000, 0), false, 0);
        r.push(decode_all(p).remove(0), t0, &mut out);
        r.poll(t0 + Duration::from_millis(60), &mut out);
        assert_eq!(out.last(), Some(&ReassemblyEvent::NeedKeyframe));
    }

    #[test]
    fn wraparound_ids() {
        assert!(newer(0, u32::MAX));
        assert!(newer(5, 3));
        assert!(!newer(3, 5));
    }
}
