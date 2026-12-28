//! Framing-safe, bounded outbound frame queue with control-over-bulk priority.
//!
//! Guarantees:
//! - Frames are pushed atomically (never partially enqueued).
//! - Once a frame starts draining to `stdout`, it finishes completely before
//!   switching lanes, so binary framing on the wire is never corrupted.
//! - Between frames, control frames (`READY`, `PONG`, `PEN_STATE`, `ACK`,
//!   `DEVICE_ERROR`) are always served ahead of bulk `RM_FILE` frames.

/// Error returned when a frame does not fit in its target queue lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    EmptyFrame,
    Full,
}

/// Priority lane for outbound frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Control,
    Bulk,
}

/// Fixed-capacity byte ring buffer that tracks complete frame boundaries.
#[derive(Debug, Clone)]
struct FrameRing<const BYTE_CAP: usize, const MAX_FRAMES: usize> {
    bytes: [u8; BYTE_CAP],
    byte_head: usize,
    byte_len: usize,
    frame_lens: [usize; MAX_FRAMES],
    frame_head: usize,
    frame_count: usize,
}

impl<const BYTE_CAP: usize, const MAX_FRAMES: usize> FrameRing<BYTE_CAP, MAX_FRAMES> {
    const fn new() -> Self {
        Self {
            bytes: [0; BYTE_CAP],
            byte_head: 0,
            byte_len: 0,
            frame_lens: [0; MAX_FRAMES],
            frame_head: 0,
            frame_count: 0,
        }
    }

    const fn is_empty(&self) -> bool {
        self.frame_count == 0
    }

    const fn free_bytes(&self) -> usize {
        BYTE_CAP.saturating_sub(self.byte_len)
    }

    fn push_frame(&mut self, frame: &[u8]) -> Result<(), QueueError> {
        if frame.is_empty() {
            return Err(QueueError::EmptyFrame);
        }
        if self.frame_count >= MAX_FRAMES || frame.len() > self.free_bytes() {
            return Err(QueueError::Full);
        }

        let tail = self.byte_head.saturating_add(self.byte_len) % BYTE_CAP;
        let first_part = BYTE_CAP.saturating_sub(tail);
        if frame.len() <= first_part {
            let dst = self
                .bytes
                .get_mut(tail..tail.saturating_add(frame.len()))
                .ok_or(QueueError::Full)?;
            dst.copy_from_slice(frame);
        } else {
            let (left, right) = frame.split_at_checked(first_part).ok_or(QueueError::Full)?;
            let dst1 = self
                .bytes
                .get_mut(tail..BYTE_CAP)
                .ok_or(QueueError::Full)?;
            dst1.copy_from_slice(left);
            let dst2 = self.bytes.get_mut(0..right.len()).ok_or(QueueError::Full)?;
            dst2.copy_from_slice(right);
        }

        let frame_tail = self.frame_head.saturating_add(self.frame_count) % MAX_FRAMES;
        let slot = self.frame_lens.get_mut(frame_tail).ok_or(QueueError::Full)?;
        *slot = frame.len();
        self.frame_count = self.frame_count.saturating_add(1);
        self.byte_len = self.byte_len.saturating_add(frame.len());
        Ok(())
    }

    /// Returns the remaining bytes of the front frame, if any.
    fn front_frame_len(&self) -> Option<usize> {
        if self.frame_count == 0 {
            return None;
        }
        self.frame_lens.get(self.frame_head).copied()
    }

    /// Returns the largest contiguous readable slice belonging to the front frame.
    fn peek_front_contiguous(&self) -> &[u8] {
        let Some(front_len) = self.front_frame_len() else {
            return &[];
        };
        let take = front_len.min(BYTE_CAP.saturating_sub(self.byte_head));
        self.bytes
            .get(self.byte_head..self.byte_head.saturating_add(take))
            .unwrap_or(&[])
    }

    /// Advances the front frame by `n` written bytes. Returns `true` if the front
    /// frame has now been completely drained.
    fn advance(&mut self, n: usize) -> bool {
        let Some(front_len) = self.front_frame_len() else {
            return true;
        };
        let step = n.min(front_len);
        self.byte_head = self.byte_head.saturating_add(step) % BYTE_CAP;
        self.byte_len = self.byte_len.saturating_sub(step);

        let remaining = front_len.saturating_sub(step);
        if remaining == 0 {
            self.frame_head = self.frame_head.saturating_add(1) % MAX_FRAMES;
            self.frame_count = self.frame_count.saturating_sub(1);
            true
        } else {
            if let Some(slot) = self.frame_lens.get_mut(self.frame_head) {
                *slot = remaining;
            }
            false
        }
    }
}

/// Two-lane bounded outbound frame queue.
///
/// * `CTRL_BYTES` / `CTRL_FRAMES`: capacity for high-priority control frames.
/// * `BULK_BYTES` / `BULK_FRAMES`: capacity for `RM_FILE` frames.
#[derive(Debug, Clone)]
pub struct OutboundQueue<
    const CTRL_BYTES: usize,
    const CTRL_FRAMES: usize,
    const BULK_BYTES: usize,
    const BULK_FRAMES: usize,
> {
    ctrl: FrameRing<CTRL_BYTES, CTRL_FRAMES>,
    bulk: FrameRing<BULK_BYTES, BULK_FRAMES>,
    in_flight: Option<Lane>,
}

impl<
        const CTRL_BYTES: usize,
        const CTRL_FRAMES: usize,
        const BULK_BYTES: usize,
        const BULK_FRAMES: usize,
    > OutboundQueue<CTRL_BYTES, CTRL_FRAMES, BULK_BYTES, BULK_FRAMES>
{
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ctrl: FrameRing::new(),
            bulk: FrameRing::new(),
            in_flight: None,
        }
    }

    /// Returns `true` when no frames are pending (daemon should disarm `EPOLLOUT`).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ctrl.is_empty() && self.bulk.is_empty()
    }

    /// Atomically enqueues a high-priority control frame.
    pub fn push_control(&mut self, frame: &[u8]) -> Result<(), QueueError> {
        self.ctrl.push_frame(frame)
    }

    /// Atomically enqueues a bulk (`RM_FILE`) frame.
    pub fn push_bulk(&mut self, frame: &[u8]) -> Result<(), QueueError> {
        self.bulk.push_frame(frame)
    }

    /// Returns the next contiguous slice to pass to non-blocking `write(stdout, ...)`.
    ///
    /// Never switches lanes mid-frame. Between frames, always prefers `Control`
    /// over `Bulk`.
    pub fn peek_write_slice(&mut self) -> &[u8] {
        let lane = match self.in_flight {
            Some(l) => l,
            None => {
                if !self.ctrl.is_empty() {
                    self.in_flight = Some(Lane::Control);
                    Lane::Control
                } else if !self.bulk.is_empty() {
                    self.in_flight = Some(Lane::Bulk);
                    Lane::Bulk
                } else {
                    return &[];
                }
            }
        };

        match lane {
            Lane::Control => self.ctrl.peek_front_contiguous(),
            Lane::Bulk => self.bulk.peek_front_contiguous(),
        }
    }

    /// Records that `n` bytes returned by [`Self::peek_write_slice`] were written.
    pub fn advance_written(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let Some(lane) = self.in_flight else {
            return;
        };
        let frame_done = match lane {
            Lane::Control => self.ctrl.advance(n),
            Lane::Bulk => self.bulk.advance(n),
        };
        if frame_done {
            self.in_flight = None;
        }
    }
}

impl<
        const CTRL_BYTES: usize,
        const CTRL_FRAMES: usize,
        const BULK_BYTES: usize,
        const BULK_FRAMES: usize,
    > Default for OutboundQueue<CTRL_BYTES, CTRL_FRAMES, BULK_BYTES, BULK_FRAMES>
{
    fn default() -> Self {
        Self::new()
    }
}
