//! Syscall-independent event-loop engine for `rm-bridge-daemon`.
//!
//! Separates the single-threaded `epoll` state machine from Linux syscalls via
//! [`DeviceIo`] so Layer 3 Deterministic Simulation Testing (DST) can run on
//! macOS and Linux with seeded fault injection.

use rm_bridge_core::coalesce::Coalescer;
use rm_bridge_core::fsm::{
    ActionList, FsmAction, FsmConfig, PhysicalPen, SessionFsm, SessionPhase, UinputAction,
};
use rm_bridge_core::protocol::{
    classify_host_frame, encode_device_message, encode_handshake_flags, encode_rle_gray,
    AckStatus, DeviceErrorCode, DeviceMessage, FrameDecoder, FramingError, HostFrame,
    HostFrameError, PenStateKind, PushResult, HEADER_SIZE, READY_FLAG_ALLOW_SCREEN,
    READY_FLAG_ALLOW_WRITE, SCREEN_FMT_GRAY8_RLE, SCREEN_FMT_RGB332_RLE,
};
use rm_bridge_core::queue::OutboundQueue;
use rm_bridge_core::ui_fsm::{
    observe_rgb332_screen, observe_screen, UiEvent, UiStateFsm, UiStatus, SCREEN_HEIGHT,
    SCREEN_WIDTH,
};

/// Default file-change debounce window (100 ms).
pub const DEFAULT_DEBOUNCE_US: u64 = 100_000;

/// Delay after pen/finger lift before observing the framebuffer (250 ms) so `xochitl` finishes repainting.
pub const DEFAULT_UI_SETTLE_US: u64 = 250_000;

/// Abstracted I/O error returned by [`DeviceIo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    WouldBlock,
    Interrupted,
    BrokenPipe,
    FileTooLarge,
    Other,
}

/// Abstracted `inotify` event returned by [`DeviceIo::read_inotify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    Modified(Vec<u8>),
    Overflow,
}

/// Readiness flags returned by [`DeviceIo::poll`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollMask {
    pub stdin_readable: bool,
    pub stdout_writable: bool,
    pub signal_fired: bool,
    pub timer_fired: bool,
    pub inotify_readable: bool,
    pub evdev_readable: bool,
}

/// Minimal synchronous I/O trait separating the `epoll` loop from Linux syscalls.
pub trait DeviceIo {
    fn now_us(&self) -> u64;
    fn poll(
        &mut self,
        want_stdout_write: bool,
        next_deadline_us: Option<u64>,
    ) -> Result<PollMask, IoError>;
    fn read_stdin(&mut self, buf: &mut [u8]) -> Result<usize, IoError>;
    fn write_stdout(&mut self, buf: &[u8]) -> Result<usize, IoError>;
    fn read_signal(&mut self) -> Result<bool, IoError>;
    fn read_evdev(&mut self) -> Result<Option<PhysicalPen>, IoError>;
    fn read_inotify(&mut self) -> Result<Option<WatchEvent>, IoError>;
    fn read_rm_file(&mut self, rel_path: &[u8], out: &mut [u8]) -> Result<usize, IoError>;
    fn apply_uinput(&mut self, action: UinputAction) -> Result<(), IoError>;
    fn destroy_uinput(&mut self);
    fn capture_screen(
        &mut self,
        _format: u8,
        _out: &mut [u8],
    ) -> Result<(u16, u16, usize), IoError> {
        Err(IoError::Other)
    }
}

/// Single-threaded daemon engine wired to `rm-bridge-core`.
pub struct Engine<
    const MAX_S: usize,
    const MAX_P: usize,
    const CTRL_B: usize,
    const CTRL_F: usize,
    const BULK_B: usize,
    const BULK_F: usize,
    const COAL_N: usize,
    const COAL_PATH: usize,
> {
    fsm: SessionFsm<MAX_S, MAX_P>,
    ui_fsm: UiStateFsm,
    ui_observe_deadline_us: Option<u64>,
    decoder: FrameDecoder,
    queue: OutboundQueue<CTRL_B, CTRL_F, BULK_B, BULK_F>,
    coalescer: Coalescer<COAL_N, COAL_PATH>,
    debounce_us: u64,
    max_frame_size: usize,
    rx_payload_buf: Box<[u8]>,
    file_buf: Box<[u8]>,
    tx_scratch: Box<[u8]>,
    stdin_chunk_buf: [u8; 4096],
    uinput_destroyed: bool,
}

impl<
        const MAX_S: usize,
        const MAX_P: usize,
        const CTRL_B: usize,
        const CTRL_F: usize,
        const BULK_B: usize,
        const BULK_F: usize,
        const COAL_N: usize,
        const COAL_PATH: usize,
    > Engine<MAX_S, MAX_P, CTRL_B, CTRL_F, BULK_B, BULK_F, COAL_N, COAL_PATH>
{
    /// Allocates reusable I/O buffers once at startup.
    #[must_use]
    pub fn new(
        config: FsmConfig,
        initial_pen: PhysicalPen,
        start_us: u64,
        max_frame_size: usize,
        debounce_us: u64,
    ) -> Self {
        let tx_cap = HEADER_SIZE.saturating_add(max_frame_size);
        let ui_observe_deadline_us = config.allow_screen.then_some(start_us);
        Self {
            fsm: SessionFsm::new(config, initial_pen, start_us),
            ui_fsm: UiStateFsm::new(),
            ui_observe_deadline_us,
            decoder: FrameDecoder::new(),
            queue: OutboundQueue::new(),
            coalescer: Coalescer::new(),
            debounce_us,
            max_frame_size,
            rx_payload_buf: vec![0u8; max_frame_size].into_boxed_slice(),
            file_buf: vec![0u8; max_frame_size].into_boxed_slice(),
            tx_scratch: vec![0u8; tx_cap].into_boxed_slice(),
            stdin_chunk_buf: [0u8; 4096],
            uinput_destroyed: false,
        }
    }

    #[must_use]
    pub const fn phase(&self) -> SessionPhase {
        self.fsm.phase()
    }

    #[must_use]
    pub const fn has_pending_writes(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Enqueues the `b"RMB1" + READY` startup handshake.
    pub fn enqueue_handshake(&mut self) {
        let cfg = self.fsm.config();
        let flags = (u8::from(cfg.allow_write) * READY_FLAG_ALLOW_WRITE)
            | (u8::from(cfg.allow_screen) * READY_FLAG_ALLOW_SCREEN);
        if let Ok(n) = encode_handshake_flags(flags, &mut self.tx_scratch) {
            if let Some(frame) = self.tx_scratch.get(..n) {
                let _ = self.queue.push_control(frame);
            }
        }
    }

    /// Computes the next `CLOCK_BOOTTIME` deadline across FSM, coalescer, and UI observer.
    #[must_use]
    pub fn next_deadline_us(&self) -> Option<u64> {
        let mut best = self.fsm.next_deadline_us();
        if let Some(d) = self.coalescer.next_deadline_us() {
            best = Some(best.map_or(d, |cur| cur.min(d)));
        }
        if let Some(d) = self.ui_observe_deadline_us {
            best = Some(best.map_or(d, |cur| cur.min(d)));
        }
        best
    }

    /// Executes a single `epoll` iteration. Returns `true` while the session is running.
    pub fn step(&mut self, io: &mut impl DeviceIo) -> bool {
        if self.fsm.phase() == SessionPhase::Shutdown {
            self.finish_teardown(io);
            return false;
        }

        let mask = match io.poll(!self.queue.is_empty(), self.next_deadline_us()) {
            Ok(m) => m,
            Err(IoError::Interrupted | IoError::WouldBlock) => return true,
            Err(_) => {
                self.trigger_disconnect(io);
                return false;
            }
        };

        // 1. Signal delivery triggers immediate clean teardown.
        if mask.signal_fired {
            if let Ok(true) = io.read_signal() {
                self.trigger_disconnect(io);
                return false;
            }
        }

        // 2. Prioritize physical stylus preemption before anything else.
        if mask.evdev_readable {
            loop {
                match io.read_evdev() {
                    Ok(Some(pen)) => {
                        let now = io.now_us();
                        if self.fsm.config().allow_screen && pen.is_present() {
                            self.ui_observe_deadline_us = None;
                            let prev = self.ui_fsm.status();
                            self.ui_fsm.step(UiEvent::PhysicalInput);
                            self.emit_ui_state_if_changed(prev);
                        }
                        let actions = self.fsm.on_physical_pen(pen, now);
                        self.apply_actions(actions, io);
                    }
                    Ok(None) | Err(IoError::WouldBlock) => break,
                    Err(IoError::Interrupted) => continue,
                    Err(_) => {
                        self.trigger_disconnect(io);
                        return false;
                    }
                }
            }
        }

        // 3. Drain non-blocking stdin until EAGAIN or EOF.
        if mask.stdin_readable && self.fsm.phase() == SessionPhase::Running {
            self.drain_stdin(io);
        }

        // 4. Drain non-blocking inotify events.
        if mask.inotify_readable && self.fsm.phase() == SessionPhase::Running {
            self.drain_inotify(io);
        }

        // 5. Handle timerfd tick (watchdog, cooldown, stroke pacing, file debounce, UI settle).
        if mask.timer_fired && self.fsm.phase() == SessionPhase::Running {
            let now = io.now_us();
            let actions = self.fsm.on_tick(now);
            self.apply_actions(actions, io);
            if self.fsm.phase() == SessionPhase::Running {
                self.flush_ready_files(now, io);
            }
            if self.fsm.phase() == SessionPhase::Running {
                if let Some(due) = self.ui_observe_deadline_us {
                    if now >= due {
                        self.ui_observe_deadline_us = None;
                        self.observe_and_emit_ui_state(io);
                    }
                }
            }
        }

        // 6. Drain non-blocking stdout while EPOLLOUT is armed.
        if mask.stdout_writable && !self.queue.is_empty() {
            self.drain_stdout(io);
        }

        if self.fsm.phase() == SessionPhase::Shutdown {
            self.finish_teardown(io);
            return false;
        }
        true
    }

    fn drain_stdin(&mut self, io: &mut impl DeviceIo) {
        loop {
            let n = match io.read_stdin(&mut self.stdin_chunk_buf) {
                Ok(0) => {
                    self.trigger_disconnect(io);
                    return;
                }
                Ok(n) => n,
                Err(IoError::WouldBlock) => return,
                Err(IoError::Interrupted) => continue,
                Err(_) => {
                    self.trigger_disconnect(io);
                    return;
                }
            };

            let mut offset = 0usize;
            while offset < n && self.fsm.phase() == SessionPhase::Running {
                let Some(chunk) = self.stdin_chunk_buf.get(offset..n) else {
                    break;
                };
                match self
                    .decoder
                    .push(chunk, &mut self.rx_payload_buf, self.max_frame_size)
                {
                    Ok(PushResult::NeedMore { consumed }) => {
                        if consumed == 0 {
                            break;
                        }
                        offset = offset.saturating_add(consumed);
                    }
                    Ok(PushResult::FrameReady { consumed, header }) => {
                        offset = offset.saturating_add(consumed);
                        let payload_len = usize::try_from(header.len).unwrap_or(0);
                        let now = io.now_us();
                        let actions = self.dispatch_host_frame(header, payload_len, now);
                        self.apply_actions(actions, io);
                    }
                    Err(FramingError::FrameTooLarge { .. }) => {
                        self.enqueue_control(&DeviceMessage::DeviceError(
                            DeviceErrorCode::FrameTooLarge,
                        ));
                        self.drain_stdout(io);
                        self.trigger_disconnect(io);
                        return;
                    }
                }
            }
        }
    }

    fn dispatch_host_frame(
        &mut self,
        header: rm_bridge_core::protocol::FrameHeader,
        payload_len: usize,
        now_us: u64,
    ) -> ActionList {
        let payload = self.rx_payload_buf.get(..payload_len).unwrap_or(&[]);
        match classify_host_frame(header, payload) {
            Ok(HostFrame::Ping { seq }) => self.fsm.on_ping(seq, now_us),
            Ok(HostFrame::Abort { seq }) => self.fsm.on_abort(seq, now_us),
            Ok(HostFrame::DrawStrokes { seq, payload }) => {
                let actions = self.fsm.on_draw_strokes(seq, payload, now_us);
                let started_drawing = (0..4)
                    .filter_map(|i| actions.get(i))
                    .any(|a| matches!(a, FsmAction::Uinput(_)));
                if self.fsm.config().allow_screen && started_drawing {
                    let prev = self.ui_fsm.status();
                    self.ui_fsm.step(UiEvent::HostAction);
                    self.emit_ui_state_if_changed(prev);
                }
                actions
            }
            Ok(HostFrame::CaptureScreen { seq, format }) => {
                self.fsm.on_capture_screen(seq, format, now_us)
            }
            Err(HostFrameError::UnknownType { seq, .. }) => self.fsm.on_unknown_type(seq, now_us),
            Err(HostFrameError::BadPayload { seq }) => self.fsm.on_bad_payload(seq, now_us),
        }
    }

    fn drain_inotify(&mut self, io: &mut impl DeviceIo) {
        loop {
            match io.read_inotify() {
                Ok(Some(WatchEvent::Modified(path))) => {
                    let now = io.now_us();
                    let _ = self.coalescer.record(&path, now, self.debounce_us);
                }
                Ok(Some(WatchEvent::Overflow)) => {
                    self.coalescer.clear();
                    self.enqueue_control(&DeviceMessage::DeviceError(
                        DeviceErrorCode::InotifyOverflow,
                    ));
                }
                Ok(None) | Err(IoError::WouldBlock) => break,
                Err(IoError::Interrupted) => continue,
                Err(_) => break,
            }
        }
    }

    fn flush_ready_files(&mut self, now_us: u64, io: &mut impl DeviceIo) {
        let mut path_buf = [0u8; COAL_PATH];
        let max_rm_bytes = BULK_B
            .saturating_sub(HEADER_SIZE.saturating_add(COAL_PATH).saturating_add(16))
            .min(self.file_buf.len());
        while let Some(path_len) = self.coalescer.pop_ready(now_us, &mut path_buf) {
            let Some(rel_path) = path_buf.get(..path_len) else {
                break;
            };
            let Some(rm_slice) = self.file_buf.get_mut(..max_rm_bytes) else {
                break;
            };
            match io.read_rm_file(rel_path, rm_slice) {
                Ok(file_len) => {
                    if let Some(data) = self.file_buf.get(..file_len) {
                        let msg = DeviceMessage::RmFile { rel_path, data };
                        if let Ok(n) = encode_device_message(&msg, &mut self.tx_scratch) {
                            if let Some(frame) = self.tx_scratch.get(..n) {
                                let _ = self.queue.push_bulk(frame);
                            }
                        }
                    }
                }
                Err(IoError::FileTooLarge) => {
                    self.enqueue_control(&DeviceMessage::DeviceError(
                        DeviceErrorCode::FileTooLarge,
                    ));
                }
                Err(_) => {}
            }
        }
    }

    fn drain_stdout(&mut self, io: &mut impl DeviceIo) {
        loop {
            let slice = self.queue.peek_write_slice();
            if slice.is_empty() {
                break;
            }
            match io.write_stdout(slice) {
                Ok(0) => break,
                Ok(n) => self.queue.advance_written(n),
                Err(IoError::WouldBlock) => break,
                Err(IoError::Interrupted) => continue,
                Err(IoError::BrokenPipe) | Err(_) => {
                    self.trigger_disconnect(io);
                    break;
                }
            }
        }
    }

    fn enqueue_control(&mut self, msg: &DeviceMessage<'_>) {
        if let Ok(n) = encode_device_message(msg, &mut self.tx_scratch) {
            if let Some(frame) = self.tx_scratch.get(..n) {
                let _ = self.queue.push_control(frame);
            }
        }
    }

    fn apply_actions(&mut self, actions: ActionList, io: &mut impl DeviceIo) {
        for idx in 0..4 {
            let Some(action) = actions.get(idx) else {
                break;
            };
            match action {
                FsmAction::SendPong { seq } => {
                    self.enqueue_control(&DeviceMessage::Pong { seq });
                }
                FsmAction::SendAck { seq, status } => {
                    self.enqueue_control(&DeviceMessage::Ack { seq, status });
                    if self.fsm.config().allow_screen
                        && status == AckStatus::Ok
                        && matches!(self.ui_fsm.status(), UiStatus::Stale(_))
                    {
                        self.ui_observe_deadline_us =
                            Some(io.now_us().saturating_add(DEFAULT_UI_SETTLE_US));
                    }
                }
                FsmAction::SendPenState(st) => {
                    self.enqueue_control(&DeviceMessage::PenState(st));
                    if self.fsm.config().allow_screen && st == PenStateKind::Idle {
                        self.ui_observe_deadline_us =
                            Some(io.now_us().saturating_add(DEFAULT_UI_SETTLE_US));
                    }
                }
                FsmAction::Uinput(uact) => {
                    let _ = io.apply_uinput(uact);
                }
                FsmAction::CaptureScreen { seq, format } => {
                    self.handle_capture_screen(seq, format, io);
                }
                FsmAction::Shutdown => {
                    self.finish_teardown(io);
                }
            }
        }
    }

    fn handle_capture_screen(&mut self, seq: u32, format: u8, io: &mut impl DeviceIo) {
        let Ok((width, height, raw_len)) = io.capture_screen(format, &mut self.file_buf) else {
            self.enqueue_control(&DeviceMessage::Ack {
                seq,
                status: AckStatus::BadPayload,
            });
            return;
        };
        // Opportunistically update UiStateFsm from the just-captured framebuffer.
        self.observe_file_buf_and_emit(format, raw_len);
        let Some(pixels) = self.file_buf.get(..raw_len) else {
            self.enqueue_control(&DeviceMessage::Ack {
                seq,
                status: AckStatus::BadPayload,
            });
            return;
        };
        let Ok(rle_len) = encode_rle_gray(pixels, &mut self.rx_payload_buf) else {
            self.enqueue_control(&DeviceMessage::Ack {
                seq,
                status: AckStatus::BadPayload,
            });
            return;
        };
        let Some(rle_data) = self.rx_payload_buf.get(..rle_len) else {
            self.enqueue_control(&DeviceMessage::Ack {
                seq,
                status: AckStatus::BadPayload,
            });
            return;
        };
        let msg = DeviceMessage::ScreenFrame {
            seq,
            width,
            height,
            format,
            data: rle_data,
        };
        if let Ok(n) = encode_device_message(&msg, &mut self.tx_scratch) {
            if let Some(frame) = self.tx_scratch.get(..n) {
                if self.queue.push_bulk(frame).is_ok() {
                    return;
                }
            }
        }
        self.enqueue_control(&DeviceMessage::Ack {
            seq,
            status: AckStatus::Busy,
        });
    }

    fn emit_ui_state_if_changed(&mut self, prev: UiStatus) {
        let cur = self.ui_fsm.status();
        if cur != prev {
            self.enqueue_control(&DeviceMessage::UiState {
                status: cur,
                can_draw: self.ui_fsm.can_draw(),
            });
        }
    }

    fn observe_file_buf_and_emit(&mut self, format: u8, raw_len: usize) {
        let expected = SCREEN_WIDTH * SCREEN_HEIGHT;
        if raw_len != expected {
            return;
        }
        let Some(pixels) = self.file_buf.get(..raw_len) else {
            return;
        };
        let state = if format == SCREEN_FMT_RGB332_RLE {
            observe_rgb332_screen(pixels)
        } else if format == SCREEN_FMT_GRAY8_RLE {
            observe_screen(pixels, None)
        } else {
            return;
        };
        let prev = self.ui_fsm.status();
        self.ui_fsm.step(UiEvent::FrameObserved(state));
        self.emit_ui_state_if_changed(prev);
    }

    fn observe_and_emit_ui_state(&mut self, io: &mut impl DeviceIo) {
        let Ok((_width, _height, raw_len)) =
            io.capture_screen(SCREEN_FMT_RGB332_RLE, &mut self.file_buf)
        else {
            return;
        };
        self.observe_file_buf_and_emit(SCREEN_FMT_RGB332_RLE, raw_len);
    }

    fn trigger_disconnect(&mut self, io: &mut impl DeviceIo) {
        let actions = self.fsm.on_disconnect();
        self.apply_actions(actions, io);
        self.finish_teardown(io);
    }

    fn finish_teardown(&mut self, io: &mut impl DeviceIo) {
        if !self.uinput_destroyed {
            io.destroy_uinput();
            self.uinput_destroyed = true;
        }
    }
}
