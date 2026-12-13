use alloc::vec::Vec;

use crate::options::INITIAL_WINDOW_SIZE;
use crate::{SegmentFlags, SegmentMeta, SeqN};

use crate::queue::BlobQueue;

/// What happened to an incoming segment given to [`RxBuffer::on_segment`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxOutcome {
    /// New data (or FIN) was delivered in order, and `ackd` advanced
    Delivered,
    /// The segment is ahead of `ackd`, and was stored until the gap is filled
    OutOfOrder,
    /// Everything in the segment had already been received
    Duplicate,
}

#[derive(Debug, Clone)]
pub struct RxBuffer {
    /// ACK'd user-readable data
    buffer: BlobQueue,
    /// Next expected sequence number (RCV.NXT), everything before this has been ACK'd
    pub ackd: SeqN,
    /// Window size
    window: u16,
    /// Initial sequence number
    init_seqn: SeqN,
    /// Segments received ahead of `ackd`, within the window.
    /// Delivered once the missing data before them arrives.
    out_of_order: Vec<SegmentMeta>,
}
impl RxBuffer {
    /// Called when in Listen state and a new SYN packet arrives,
    /// or when in SynSent state and a new SYN-ACK packet arrives
    pub fn init(&mut self, seqn: SeqN) {
        log::trace!("Init seqn={}", seqn);
        self.init_seqn = seqn;
        self.ackd = seqn.wrapping_add(1); // +1 because SYN
    }

    /// Is `seqn` within the currently advertised receive window
    pub fn in_window(&self, seqn: SeqN) -> bool {
        let wnd = self.curr_window();
        wnd != 0
            && seqn.in_range_inclusive(
                self.ackd,
                self.ackd.wrapping_add(wnd as u32).wrapping_sub(1),
            )
    }

    pub fn window_size(&self) -> u16 {
        self.window
    }

    /// FIN has been received (in order). No more data will arrive.
    pub fn fin_received(&self) -> bool {
        self.buffer.fin()
    }

    pub fn available_bytes(&self) -> usize {
        self.buffer.available_bytes()
    }

    /// Takes up to `limit` bytes, if any are available
    pub fn read_bytes(&mut self, limit: usize) -> Vec<u8> {
        if limit == 0 {
            return Vec::new();
        }
        self.buffer.read_bytes(limit).0
    }

    /// Handle an acceptable segment carrying data and/or FIN.
    pub fn on_segment(&mut self, seg: SegmentMeta) -> RxOutcome {
        debug_assert!(seg.seq_size() != 0);

        if self.buffer.fin() {
            return RxOutcome::Duplicate;
        }

        let Some(seg) = self.trim(seg) else {
            return RxOutcome::Duplicate;
        };

        if seg.seqn != self.ackd {
            log::trace!(
                "Out-of-order segment {} != {}, storing",
                seg.seqn,
                self.ackd
            );
            match self.out_of_order.iter_mut().find(|s| s.seqn == seg.seqn) {
                Some(existing) if existing.seq_size() >= seg.seq_size() => {}
                Some(existing) => *existing = seg,
                None => self.out_of_order.push(seg),
            }
            return RxOutcome::OutOfOrder;
        }

        self.write(seg);

        // Deliver any stored segments that are now in order
        loop {
            if self.buffer.fin() {
                self.out_of_order.clear();
                break;
            }

            let mut progress = false;
            for s in core::mem::take(&mut self.out_of_order) {
                match self.trim(s) {
                    None => {} // Already covered
                    Some(s) if s.seqn == self.ackd && !self.buffer.fin() => {
                        self.write(s);
                        progress = true;
                    }
                    Some(s) => self.out_of_order.push(s),
                }
            }
            if !progress {
                break;
            }
        }

        RxOutcome::Delivered
    }

    /// Remove the part of the segment that has already been received.
    /// Returns None if nothing new remains.
    fn trim(&self, mut seg: SegmentMeta) -> Option<SegmentMeta> {
        if seg.seqn_after().lte(self.ackd) {
            return None;
        }
        if seg.seqn.lt(self.ackd) {
            debug_assert!(!seg.flags.contains(SegmentFlags::SYN));
            let skip = self.ackd.raw().wrapping_sub(seg.seqn.raw()) as usize;
            debug_assert!(skip <= seg.data.len());
            seg.data.drain(..skip.min(seg.data.len()));
            seg.seqn = self.ackd;
        }
        Some(seg)
    }

    /// Write an in-order segment to the user-readable buffer
    fn write(&mut self, seg: SegmentMeta) {
        debug_assert_eq!(seg.seqn, self.ackd);
        self.ackd = self.ackd.wrapping_add(seg.seq_size());
        self.buffer.write_bytes(seg.data);
        if seg.flags.contains(SegmentFlags::FIN) {
            log::trace!("Network FIN");
            self.buffer.mark_fin();
        }
    }

    /// This can be returned with new packets as window field value
    pub fn curr_window(&self) -> u16 {
        if self.buffer.fin() {
            return 0;
        }

        let av = self.available_bytes();
        if av >= self.window as usize {
            0
        } else {
            self.window - (av as u16)
        }
    }
}

impl Default for RxBuffer {
    fn default() -> Self {
        Self {
            buffer: BlobQueue::new(),
            ackd: SeqN::ZERO,
            window: INITIAL_WINDOW_SIZE,
            init_seqn: SeqN::ZERO,
            out_of_order: Vec::new(),
        }
    }
}
