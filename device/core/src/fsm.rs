//! Session, physical-pen yield/cooldown, and `DRAW_STROKES` pacing FSM.
//!
//! All timestamps are monotonic `CLOCK_BOOTTIME` microseconds (`u64`).
//! Coordinates are clamped to verified reMarkable Paper Pro `event2` ranges.

use crate::protocol::{AckStatus, DrawTool, PenStateKind, Point, StrokeBatch};

/// Verified Paper Pro `ABS_X` upper bound (`0..=11180`).
pub const ABS_X_MAX: u16 = 11_180;
/// Verified Paper Pro `ABS_Y` upper bound (`0..=15340`).
pub const ABS_Y_MAX: u16 = 15_340;
/// Verified Paper Pro `ABS_PRESSURE` upper bound (`0..=4096`).
pub const ABS_PRESSURE_MAX: u16 = 4096;
/// Verified Paper Pro `ABS_TILT_X` / `ABS_TILT_Y` lower bound.
pub const ABS_TILT_MIN: i16 = -9000;
/// Verified Paper Pro `ABS_TILT_X` / `ABS_TILT_Y` upper bound.
pub const ABS_TILT_MAX: i16 = 9000;

/// Default minimum microseconds between emitted points (clamped in `core`).
pub const DEFAULT_MIN_DELAY_US: u16 = 200;
/// Minimum pen-up gap between consecutive strokes (`3.5 ms`, ~1 digitizer frame)
/// so `xochitl` cleanly commits each stroke even at fast intra-stroke `delay_us`.
pub const DEFAULT_MIN_INTER_STROKE_GAP_US: u64 = 3_500;
/// Default physical-pen release cooldown before virtual drawing can resume (500 ms).
pub const DEFAULT_COOLDOWN_US: u64 = 500_000;
/// Default host watchdog timeout (15 s).
pub const DEFAULT_WATCHDOG_TIMEOUT_US: u64 = 15_000_000;

/// Static configuration for [`SessionFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsmConfig {
    pub allow_write: bool,
    pub allow_screen: bool,
    pub cooldown_us: u64,
    pub watchdog_timeout_us: u64,
    pub min_delay_us: u16,
    pub min_inter_stroke_gap_us: u64,
}

impl FsmConfig {
    #[must_use]
    pub const fn new(allow_write: bool) -> Self {
        Self {
            allow_write,
            allow_screen: false,
            cooldown_us: DEFAULT_COOLDOWN_US,
            watchdog_timeout_us: DEFAULT_WATCHDOG_TIMEOUT_US,
            min_delay_us: DEFAULT_MIN_DELAY_US,
            min_inter_stroke_gap_us: DEFAULT_MIN_INTER_STROKE_GAP_US,
        }
    }
}

/// Physical user/device input state tracked from `/dev/input/event0..event3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhysicalPen {
    pub tool_pen: bool,
    pub tool_rubber: bool,
    pub touch: bool,
    /// Finger/palm/toolbar/pan/zoom touch on `/dev/input/event3`.
    pub finger_touch: bool,
    /// Folio cover closed (`SW_LID == 1`) on `/dev/input/event1`.
    pub folio_closed: bool,
    /// Power button pressed (`KEY_POWER == 1`) on `/dev/input/event0`.
    pub power_pressed: bool,
}

impl PhysicalPen {
    #[must_use]
    pub const fn is_present(self) -> bool {
        self.tool_pen
            || self.tool_rubber
            || self.touch
            || self.finger_touch
            || self.folio_closed
            || self.power_pressed
    }
}

/// Top-level session lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Running,
    Shutdown,
}

/// Progress within an active `DRAW_STROKES` batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawProgress {
    pub seq: u32,
    pub stroke_idx: u16,
    pub point_in_stroke: u16,
    pub flat_point_idx: u16,
    /// True after emitting `LiftTouch` between strokes, waiting one `delay_us` tick.
    pub inter_stroke_gap: bool,
    /// True after emitting the final point of the last stroke, waiting one `delay_us` tick before `LiftAll`.
    pub finishing: bool,
    pub delay_us: u64,
    pub next_tick_us: u64,
}

/// Virtual stylus state machine phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualPenState {
    Idle,
    Drawing(DrawProgress),
    Yielded { cooldown_deadline_us: Option<u64> },
}

/// Virtual `/dev/uinput` operation emitted by [`SessionFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UinputAction {
    EmitPoint {
        tool: DrawTool,
        x: u16,
        y: u16,
        pressure: u16,
        tilt_x: i16,
        tilt_y: i16,
    },
    LiftTouch,
    LiftAll { tool: DrawTool },
}

/// Side effect returned by [`SessionFsm`] transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsmAction {
    SendPong { seq: u32 },
    SendAck { seq: u32, status: AckStatus },
    SendPenState(PenStateKind),
    Uinput(UinputAction),
    CaptureScreen { seq: u32, format: u8 },
    Shutdown,
}

/// Fixed-capacity list of actions produced by a single FSM step (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionList {
    items: [Option<FsmAction>; 4],
    len: usize,
}

impl ActionList {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            items: [None; 4],
            len: 0,
        }
    }

    fn push(&mut self, action: FsmAction) {
        if let Some(slot) = self.items.get_mut(self.len) {
            *slot = Some(action);
            self.len = self.len.saturating_add(1);
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<FsmAction> {
        (idx < self.len)
            .then(|| self.items.get(idx).copied().flatten())
            .flatten()
    }

    /// Fixed-bound iterator over emitted actions.
    #[must_use]
    pub const fn iter(&self) -> ActionIter<'_> {
        ActionIter { list: self, idx: 0 }
    }
}

impl Default for ActionList {
    fn default() -> Self {
        Self::new()
    }
}

/// Lightweight index iterator over [`ActionList`].
pub struct ActionIter<'a> {
    list: &'a ActionList,
    idx: usize,
}

impl Iterator for ActionIter<'_> {
    type Item = FsmAction;

    fn next(&mut self) -> Option<Self::Item> {
        let act = self.list.get(self.idx)?;
        self.idx = self.idx.saturating_add(1);
        Some(act)
    }
}

/// Clamps a raw [`Point`] to verified Paper Pro `event2` hardware limits.
#[must_use]
pub fn clamp_point(pt: Point) -> Point {
    Point {
        x: pt.x.min(ABS_X_MAX),
        y: pt.y.min(ABS_Y_MAX),
        pressure: pt.pressure.min(ABS_PRESSURE_MAX),
        tilt_x: pt.tilt_x.clamp(ABS_TILT_MIN, ABS_TILT_MAX),
        tilt_y: pt.tilt_y.clamp(ABS_TILT_MIN, ABS_TILT_MAX),
    }
}

/// Core session, watchdog, physical-pen preemption, and stroke-pacing FSM.
#[derive(Debug, Clone)]
pub struct SessionFsm<const MAX_S: usize, const MAX_P: usize> {
    config: FsmConfig,
    phase: SessionPhase,
    physical_pen: PhysicalPen,
    virtual_state: VirtualPenState,
    active_virtual_tool: Option<DrawTool>,
    last_host_activity_us: u64,
    active_batch: StrokeBatch<MAX_S, MAX_P>,
}

impl<const MAX_S: usize, const MAX_P: usize> SessionFsm<MAX_S, MAX_P> {
    /// Creates a new FSM initialized at `start_us` with the initial `EVIOCGKEY` pen state.
    #[must_use]
    pub const fn new(config: FsmConfig, initial_pen: PhysicalPen, start_us: u64) -> Self {
        let virtual_state = if initial_pen.is_present() {
            VirtualPenState::Yielded {
                cooldown_deadline_us: None,
            }
        } else {
            VirtualPenState::Idle
        };
        Self {
            config,
            phase: SessionPhase::Running,
            physical_pen: initial_pen,
            virtual_state,
            active_virtual_tool: None,
            last_host_activity_us: start_us,
            active_batch: StrokeBatch::new_empty(),
        }
    }

    #[must_use]
    pub const fn config(&self) -> FsmConfig {
        self.config
    }

    #[must_use]
    pub const fn phase(&self) -> SessionPhase {
        self.phase
    }

    #[must_use]
    pub const fn physical_pen(&self) -> PhysicalPen {
        self.physical_pen
    }

    #[must_use]
    pub const fn virtual_state(&self) -> VirtualPenState {
        self.virtual_state
    }

    #[must_use]
    pub const fn active_virtual_tool(&self) -> Option<DrawTool> {
        self.active_virtual_tool
    }

    /// Externally visible `PEN_STATE` kind for the current state.
    #[must_use]
    pub const fn reported_pen_state(&self) -> PenStateKind {
        if self.physical_pen.is_present() {
            PenStateKind::Active
        } else {
            match self.virtual_state {
                VirtualPenState::Yielded { .. } => PenStateKind::Yielded,
                VirtualPenState::Idle | VirtualPenState::Drawing(_) => PenStateKind::Idle,
            }
        }
    }

    /// Next `CLOCK_BOOTTIME` microsecond deadline for `timerfd`.
    #[must_use]
    pub const fn next_deadline_us(&self) -> Option<u64> {
        if matches!(self.phase, SessionPhase::Shutdown) {
            return None;
        }
        let watchdog = self
            .last_host_activity_us
            .saturating_add(self.config.watchdog_timeout_us);
        let extra = match self.virtual_state {
            VirtualPenState::Idle => None,
            VirtualPenState::Drawing(p) => Some(p.next_tick_us),
            VirtualPenState::Yielded {
                cooldown_deadline_us,
            } => cooldown_deadline_us,
        };
        match extra {
            Some(t) if t < watchdog => Some(t),
            _ => Some(watchdog),
        }
    }

    #[inline]
    fn lift_virtual_tool(&mut self, out: &mut ActionList) {
        if let Some(tool) = self.active_virtual_tool.take() {
            if self.config.allow_write {
                out.push(FsmAction::Uinput(UinputAction::LiftAll { tool }));
            }
        }
    }

    #[inline]
    fn finish_draw(&mut self, seq: u32, status: AckStatus, out: &mut ActionList) {
        self.lift_virtual_tool(out);
        self.virtual_state = VirtualPenState::Idle;
        out.push(FsmAction::SendAck { seq, status });
    }

    #[inline]
    fn emit_clamped_point(&mut self, tool: DrawTool, raw_pt: Point, out: &mut ActionList) {
        let c = clamp_point(raw_pt);
        self.active_virtual_tool = Some(tool);
        out.push(FsmAction::Uinput(UinputAction::EmitPoint {
            tool,
            x: c.x,
            y: c.y,
            pressure: c.pressure,
            tilt_x: c.tilt_x,
            tilt_y: c.tilt_y,
        }));
    }

    pub fn on_ping(&mut self, seq: u32, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Running) {
            self.last_host_activity_us = now_us;
            out.push(FsmAction::SendPong { seq });
        }
        out
    }

    pub fn on_unknown_type(&mut self, seq: u32, now_us: u64) -> ActionList {
        self.reply_ack(seq, AckStatus::UnknownType, now_us)
    }

    pub fn on_bad_payload(&mut self, seq: u32, now_us: u64) -> ActionList {
        self.reply_ack(seq, AckStatus::BadPayload, now_us)
    }

    /// Handles a host `CAPTURE_SCREEN` request (gated by `allow_screen`).
    pub fn on_capture_screen(&mut self, seq: u32, format: u8, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }
        self.last_host_activity_us = now_us;
        if !self.config.allow_screen {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::ReadOnly,
            });
            return out;
        }
        out.push(FsmAction::CaptureScreen { seq, format });
        out
    }

    fn reply_ack(&mut self, seq: u32, status: AckStatus, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Running) {
            self.last_host_activity_us = now_us;
            out.push(FsmAction::SendAck { seq, status });
        }
        out
    }

    /// Handles a host `DRAW_STROKES` payload without clobbering any active batch.
    pub fn on_draw_strokes(&mut self, seq: u32, payload: &[u8], now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }
        self.last_host_activity_us = now_us;

        if !self.config.allow_write {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::ReadOnly,
            });
            return out;
        }
        if self.physical_pen.is_present()
            || matches!(self.virtual_state, VirtualPenState::Yielded { .. })
        {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::Yielded,
            });
            return out;
        }
        if matches!(self.virtual_state, VirtualPenState::Drawing(_)) {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::Busy,
            });
            return out;
        }
        if self.active_batch.parse_from_payload(payload).is_err() {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::BadPayload,
            });
            return out;
        }
        let Some(first_pt) = self.active_batch.point(0) else {
            out.push(FsmAction::SendAck {
                seq,
                status: AckStatus::BadPayload,
            });
            return out;
        };

        let delay_us = u64::from(self.active_batch.delay_us.max(self.config.min_delay_us));
        self.emit_clamped_point(self.active_batch.tool, first_pt, &mut out);

        let first_stroke_len = self.active_batch.stroke_len(0).unwrap_or(1);
        self.virtual_state = VirtualPenState::Drawing(DrawProgress {
            seq,
            stroke_idx: 0,
            point_in_stroke: 1,
            flat_point_idx: 1,
            inter_stroke_gap: false,
            finishing: self.active_batch.stroke_count == 1 && first_stroke_len == 1,
            delay_us,
            next_tick_us: now_us.saturating_add(delay_us),
        });
        out
    }

    /// Handles a host `ABORT` command (idempotent when no draw is active).
    pub fn on_abort(&mut self, seq: u32, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }
        self.last_host_activity_us = now_us;

        if let VirtualPenState::Drawing(progress) = self.virtual_state {
            self.finish_draw(progress.seq, AckStatus::Aborted, &mut out);
        }
        out.push(FsmAction::SendAck {
            seq,
            status: AckStatus::Ok,
        });
        out
    }

    /// Handles a physical stylus update from `/dev/input/event2` (or `EVIOCGKEY` resync).
    pub fn on_physical_pen(&mut self, pen: PhysicalPen, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }

        let prev_reported = self.reported_pen_state();
        self.physical_pen = pen;

        if pen.is_present() {
            if let VirtualPenState::Drawing(progress) = self.virtual_state {
                self.lift_virtual_tool(&mut out);
                out.push(FsmAction::SendAck {
                    seq: progress.seq,
                    status: AckStatus::Yielded,
                });
            }
            self.virtual_state = VirtualPenState::Yielded {
                cooldown_deadline_us: None,
            };
        } else if matches!(
            self.virtual_state,
            VirtualPenState::Yielded {
                cooldown_deadline_us: None
            }
        ) {
            self.virtual_state = if self.config.cooldown_us == 0 {
                VirtualPenState::Idle
            } else {
                VirtualPenState::Yielded {
                    cooldown_deadline_us: Some(now_us.saturating_add(self.config.cooldown_us)),
                }
            };
        }

        let new_reported = self.reported_pen_state();
        if new_reported != prev_reported {
            out.push(FsmAction::SendPenState(new_reported));
        }
        out
    }

    /// Handles a `CLOCK_BOOTTIME` `timerfd` tick.
    pub fn on_tick(&mut self, now_us: u64) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }
        if now_us.saturating_sub(self.last_host_activity_us) >= self.config.watchdog_timeout_us {
            return self.shutdown();
        }

        if let VirtualPenState::Yielded {
            cooldown_deadline_us: Some(deadline),
        } = self.virtual_state
        {
            if !self.physical_pen.is_present() && now_us >= deadline {
                let prev = self.reported_pen_state();
                self.virtual_state = VirtualPenState::Idle;
                let next = self.reported_pen_state();
                if next != prev {
                    out.push(FsmAction::SendPenState(next));
                }
            }
            return out;
        }

        let VirtualPenState::Drawing(mut progress) = self.virtual_state else {
            return out;
        };
        if now_us < progress.next_tick_us
            || !self.config.allow_write
            || self.physical_pen.is_present()
        {
            return out;
        }

        if progress.finishing {
            self.finish_draw(progress.seq, AckStatus::Ok, &mut out);
            return out;
        }

        let cur_stroke_len = self
            .active_batch
            .stroke_len(usize::from(progress.stroke_idx))
            .unwrap_or(0);

        if progress.point_in_stroke >= cur_stroke_len && !progress.inter_stroke_gap {
            let next_stroke = progress.stroke_idx.saturating_add(1);
            if next_stroke < self.active_batch.stroke_count {
                out.push(FsmAction::Uinput(UinputAction::LiftTouch));
                progress.stroke_idx = next_stroke;
                progress.point_in_stroke = 0;
                progress.inter_stroke_gap = true;
                let gap = progress.delay_us.max(self.config.min_inter_stroke_gap_us);
                progress.next_tick_us = now_us.saturating_add(gap);
                self.virtual_state = VirtualPenState::Drawing(progress);
            } else {
                self.finish_draw(progress.seq, AckStatus::Ok, &mut out);
            }
            return out;
        }

        let Some(raw_pt) = self.active_batch.point(usize::from(progress.flat_point_idx)) else {
            self.finish_draw(progress.seq, AckStatus::Ok, &mut out);
            return out;
        };

        self.emit_clamped_point(self.active_batch.tool, raw_pt, &mut out);
        progress.inter_stroke_gap = false;
        progress.point_in_stroke = progress.point_in_stroke.saturating_add(1);
        progress.flat_point_idx = progress.flat_point_idx.saturating_add(1);

        let stroke_len_now = self
            .active_batch
            .stroke_len(usize::from(progress.stroke_idx))
            .unwrap_or(0);
        if progress.stroke_idx.saturating_add(1) >= self.active_batch.stroke_count
            && progress.point_in_stroke >= stroke_len_now
        {
            progress.finishing = true;
        }
        progress.next_tick_us = now_us.saturating_add(progress.delay_us);
        self.virtual_state = VirtualPenState::Drawing(progress);
        out
    }

    /// Handles disconnect, EOF, signal, or fatal framing error.
    pub fn on_disconnect(&mut self) -> ActionList {
        self.shutdown()
    }

    fn shutdown(&mut self) -> ActionList {
        let mut out = ActionList::new();
        if matches!(self.phase, SessionPhase::Shutdown) {
            return out;
        }
        self.lift_virtual_tool(&mut out);
        self.phase = SessionPhase::Shutdown;
        self.virtual_state = VirtualPenState::Idle;
        out.push(FsmAction::Shutdown);
        out
    }
}
