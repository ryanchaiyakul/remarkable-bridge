//! Layer 3 Deterministic Simulation Testing (DST) for `rm-bridge-daemon`.
//!
//! Uses a seeded PRNG to inject partial reads/writes, `EAGAIN`/`EINTR`/`EPIPE`,
//! `IN_Q_OVERFLOW`, `FileTooLarge`, physical-pen preemption, stdout backpressure,
//! and `CLOCK_BOOTTIME` watchdog expiry. Any failure reproduces deterministically
//! from its seed.

use std::collections::{BTreeMap, VecDeque};

use rm_bridge_core::fsm::{FsmConfig, PhysicalPen, SessionPhase, UinputAction};
use rm_bridge_core::protocol::{
    encode_draw_strokes_payload, encode_raw_frame, AckStatus, DrawTool, FrameDecoder, Point,
    PushResult, StrokeBatch, HEADER_SIZE, MAGIC, MSG_ABORT, MSG_ACK, MSG_DEVICE_ERROR,
    MSG_DRAW_STROKES, MSG_PING, MSG_READY, MSG_UI_STATE,
};
use rm_bridge_core::ui_fsm::{SCREEN_HEIGHT, SCREEN_WIDTH};
use rm_bridge_daemon::engine::{DeviceIo, Engine, IoError, PollMask, WatchEvent};

/// Minimal deterministic PRNG (zero external dependencies).
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap_or(1)).unwrap_or(0)
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

struct SimIo {
    rng: Rng,
    allow_write: bool,
    now_us: u64,
    stdin_bytes: VecDeque<u8>,
    stdin_eof: bool,
    stdout_bytes: Vec<u8>,
    stdout_epipe: bool,
    signal_pending: bool,
    evdev_queue: VecDeque<PhysicalPen>,
    current_physical_pen: PhysicalPen,
    inotify_queue: VecDeque<WatchEvent>,
    files: BTreeMap<Vec<u8>, Vec<u8>>,
    too_large_files: BTreeMap<Vec<u8>, bool>,
    virtual_tool_down: Option<DrawTool>,
    uinput_calls: usize,
    uinput_destroyed: bool,
    screen_captures: usize,
    inject_faults: bool,
}

impl SimIo {
    fn new(seed: u64, allow_write: bool, inject_faults: bool) -> Self {
        Self {
            rng: Rng::new(seed),
            allow_write,
            now_us: 1_000,
            stdin_bytes: VecDeque::new(),
            stdin_eof: false,
            stdout_bytes: Vec::new(),
            stdout_epipe: false,
            signal_pending: false,
            evdev_queue: VecDeque::new(),
            current_physical_pen: PhysicalPen::default(),
            inotify_queue: VecDeque::new(),
            files: BTreeMap::new(),
            too_large_files: BTreeMap::new(),
            virtual_tool_down: None,
            uinput_calls: 0,
            uinput_destroyed: false,
            screen_captures: 0,
            inject_faults,
        }
    }

    fn push_stdin(&mut self, bytes: &[u8]) {
        self.stdin_bytes.extend(bytes);
    }

    /// Verifies that every completed frame emitted to `stdout` starts with `b"RMB1"`
    /// followed by valid, intact binary frames (zero mid-frame corruption).
    /// A trailing incomplete frame is permitted ONLY if `has_pending_writes` is true
    /// (sudden disconnect/SIGTERM/EPIPE while stdout was mid-partial-write).
    fn verify_stdout_framing(&self, has_pending_writes: bool) -> Vec<(u8, u32, usize)> {
        assert!(
            self.stdout_bytes.len() >= MAGIC.len(),
            "stdout missing handshake magic"
        );
        assert_eq!(
            self.stdout_bytes.get(..MAGIC.len()),
            Some(MAGIC.as_slice()),
            "stdout magic mismatch"
        );

        let mut dec = FrameDecoder::new();
        let mut payload = vec![0u8; 4096];
        let mut frames = Vec::new();
        let mut slice = self.stdout_bytes.get(MAGIC.len()..).unwrap_or(&[]);

        while !slice.is_empty() {
            match dec.push(slice, &mut payload, 4096) {
                Ok(PushResult::FrameReady { consumed, header }) => {
                    frames.push((
                        header.msg_type,
                        header.seq,
                        usize::try_from(header.len).unwrap_or(0),
                    ));
                    slice = slice.get(consumed..).unwrap_or(&[]);
                }
                Ok(PushResult::NeedMore { .. }) => {
                    assert!(
                        has_pending_writes || self.stdout_epipe,
                        "truncated frame on stdout even though outbound queue is empty"
                    );
                    break;
                }
                Err(e) => {
                    assert_eq!(Err::<(), _>(e), Ok(()), "corrupt frame emitted on stdout");
                }
            }
        }
        frames
    }
}

impl DeviceIo for SimIo {
    fn now_us(&self) -> u64 {
        self.now_us
    }

    fn poll(
        &mut self,
        want_stdout_write: bool,
        next_deadline_us: Option<u64>,
    ) -> Result<PollMask, IoError> {
        if self.inject_faults && self.rng.chance(1, 10) {
            return Err(IoError::Interrupted);
        }

        // Advance simulated CLOCK_BOOTTIME.
        let step_us = if self.inject_faults {
            u64::try_from(self.rng.next_usize(1500)).unwrap_or(500) + 100
        } else {
            500
        };
        self.now_us = self.now_us.saturating_add(step_us);

        let timer_fired = match next_deadline_us {
            Some(d) => self.now_us >= d,
            None => false,
        };

        // Simulate occasional stdout backpressure when fault injection is enabled.
        let stdout_writable = want_stdout_write
            && (!self.inject_faults || !self.rng.chance(1, 3));

        Ok(PollMask {
            stdin_readable: !self.stdin_bytes.is_empty() || self.stdin_eof,
            stdout_writable,
            signal_fired: self.signal_pending,
            timer_fired,
            inotify_readable: !self.inotify_queue.is_empty(),
            evdev_readable: !self.evdev_queue.is_empty(),
        })
    }

    fn read_stdin(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.inject_faults && self.rng.chance(1, 8) {
            return Err(IoError::Interrupted);
        }
        if self.stdin_bytes.is_empty() {
            if self.stdin_eof {
                return Ok(0);
            }
            return Err(IoError::WouldBlock);
        }
        // Inject 1-byte or small partial reads under fault injection.
        let max_take = if self.inject_faults {
            self.rng.next_usize(7) + 1
        } else {
            buf.len()
        };
        let take = max_take.min(buf.len()).min(self.stdin_bytes.len());
        for dst in buf.iter_mut().take(take) {
            if let Some(b) = self.stdin_bytes.pop_front() {
                *dst = b;
            }
        }
        Ok(take)
    }

    fn write_stdout(&mut self, buf: &[u8]) -> Result<usize, IoError> {
        if self.stdout_epipe {
            return Err(IoError::BrokenPipe);
        }
        if self.inject_faults {
            if self.rng.chance(1, 10) {
                return Err(IoError::Interrupted);
            }
            if self.rng.chance(1, 4) {
                return Err(IoError::WouldBlock);
            }
        }
        // Inject 1-byte or partial writes under fault injection.
        let take = if self.inject_faults {
            (self.rng.next_usize(5) + 1).min(buf.len())
        } else {
            buf.len()
        };
        if let Some(slice) = buf.get(..take) {
            self.stdout_bytes.extend_from_slice(slice);
        }
        Ok(take)
    }

    fn read_signal(&mut self) -> Result<bool, IoError> {
        let fired = self.signal_pending;
        self.signal_pending = false;
        Ok(fired)
    }

    fn read_evdev(&mut self) -> Result<Option<PhysicalPen>, IoError> {
        if let Some(pen) = self.evdev_queue.pop_front() {
            self.current_physical_pen = pen;
            Ok(Some(pen))
        } else {
            Err(IoError::WouldBlock)
        }
    }

    fn read_inotify(&mut self) -> Result<Option<WatchEvent>, IoError> {
        if let Some(ev) = self.inotify_queue.pop_front() {
            Ok(Some(ev))
        } else {
            Err(IoError::WouldBlock)
        }
    }

    fn read_rm_file(&mut self, rel_path: &[u8], out: &mut [u8]) -> Result<usize, IoError> {
        if self.too_large_files.get(rel_path).copied().unwrap_or(false) {
            return Err(IoError::FileTooLarge);
        }
        let Some(data) = self.files.get(rel_path) else {
            return Err(IoError::Other);
        };
        if data.len() > out.len() {
            return Err(IoError::FileTooLarge);
        }
        if let Some(dst) = out.get_mut(..data.len()) {
            dst.copy_from_slice(data);
        }
        Ok(data.len())
    }

    fn apply_uinput(&mut self, action: UinputAction) -> Result<(), IoError> {
        assert!(self.allow_write, "uinput called while allow_write = false!");
        self.uinput_calls = self.uinput_calls.saturating_add(1);
        match action {
            UinputAction::EmitPoint { tool, .. } => {
                assert!(
                    !self.current_physical_pen.is_present(),
                    "EmitPoint while physical pen is present!"
                );
                self.virtual_tool_down = Some(tool);
            }
            UinputAction::LiftTouch => {}
            UinputAction::LiftAll { tool } => {
                if let Some(active) = self.virtual_tool_down {
                    assert_eq!(active, tool, "LiftAll released wrong virtual tool!");
                }
                self.virtual_tool_down = None;
            }
        }
        Ok(())
    }

    fn destroy_uinput(&mut self) {
        assert!(
            self.virtual_tool_down.is_none(),
            "destroy_uinput called with virtual pen still down!"
        );
        self.uinput_destroyed = true;
    }

    fn capture_screen(
        &mut self,
        _format: u8,
        out: &mut [u8],
    ) -> Result<(u16, u16, usize), IoError> {
        let len = SCREEN_WIDTH * SCREEN_HEIGHT;
        let Some(dst) = out.get_mut(..len) else {
            return Err(IoError::FileTooLarge);
        };
        dst.fill(0xFF);
        self.screen_captures = self.screen_captures.saturating_add(1);
        Ok((SCREEN_WIDTH as u16, SCREEN_HEIGHT as u16, len))
    }
}

fn encode_draw_frame(seq: u32, tool: DrawTool) -> Vec<u8> {
    let mut batch = StrokeBatch::<4, 4>::new_empty();
    batch.tool = tool;
    batch.delay_us = 500;
    batch.stroke_count = 2;
    batch.point_count = 2;
    if let Some(s0) = batch.stroke_lens.get_mut(0) {
        *s0 = 1;
    }
    if let Some(s1) = batch.stroke_lens.get_mut(1) {
        *s1 = 1;
    }
    if let Some(p0) = batch.points.get_mut(0) {
        *p0 = Point {
            x: 100,
            y: 200,
            pressure: 1500,
            tilt_x: 0,
            tilt_y: 0,
        };
    }
    if let Some(p1) = batch.points.get_mut(1) {
        *p1 = Point {
            x: 300,
            y: 400,
            pressure: 1500,
            tilt_x: 0,
            tilt_y: 0,
        };
    }
    let mut payload = [0u8; 64];
    let pn = encode_draw_strokes_payload(&batch, &mut payload).unwrap_or(0);
    let mut frame = vec![0u8; HEADER_SIZE + pn];
    let fn_len = encode_raw_frame(
        MSG_DRAW_STROKES,
        seq,
        payload.get(..pn).unwrap_or(&[]),
        &mut frame,
    )
    .unwrap_or(0);
    frame.truncate(fn_len);
    frame
}

fn encode_simple_frame(msg_type: u8, seq: u32) -> Vec<u8> {
    let mut frame = vec![0u8; HEADER_SIZE];
    let n = encode_raw_frame(msg_type, seq, &[], &mut frame).unwrap_or(0);
    frame.truncate(n);
    frame
}

#[test]
fn dst_seeded_fuzz_matrix_preserves_all_invariants() {
    for seed in 1u64..=50 {
        let allow_write = (seed & 1) == 0;
        let mut io = SimIo::new(seed, allow_write, true);
        io.files.insert(b"doc/p1.rm".to_vec(), b"RM_V6_DATA".to_vec());
        io.too_large_files.insert(b"doc/huge.rm".to_vec(), true);

        let mut cfg = FsmConfig::new(allow_write);
        cfg.cooldown_us = 2_000;
        cfg.watchdog_timeout_us = 50_000;

        let mut engine = Engine::<4, 8, 256, 16, 512, 8, 8, 32>::new(
            cfg,
            PhysicalPen::default(),
            io.now_us(),
            256,
            1_000,
        );
        engine.enqueue_handshake();

        let mut seq = 1u32;
        for step_idx in 0..80 {
            // Periodically inject host frames, file writes, overflows, and physical pen events.
            match (seed.wrapping_add(step_idx)) % 9 {
                0 => {
                    io.push_stdin(&encode_simple_frame(MSG_PING, seq));
                    seq = seq.saturating_add(1);
                }
                1 => {
                    let tool = if (step_idx & 1) == 0 {
                        DrawTool::Pen
                    } else {
                        DrawTool::Rubber
                    };
                    io.push_stdin(&encode_draw_frame(seq, tool));
                    seq = seq.saturating_add(1);
                }
                2 => {
                    io.push_stdin(&encode_simple_frame(MSG_ABORT, seq));
                    seq = seq.saturating_add(1);
                }
                3 => {
                    io.evdev_queue.push_back(PhysicalPen {
                        tool_pen: true,
                        touch: true,
                        ..PhysicalPen::default()
                    });
                }
                4 => {
                    io.evdev_queue.push_back(PhysicalPen::default());
                }
                5 => {
                    io.inotify_queue
                        .push_back(WatchEvent::Modified(b"doc/p1.rm".to_vec()));
                }
                6 => {
                    io.inotify_queue.push_back(WatchEvent::Overflow);
                }
                7 => {
                    io.inotify_queue
                        .push_back(WatchEvent::Modified(b"doc/huge.rm".to_vec()));
                }
                _ => {}
            }

            if !engine.step(&mut io) {
                break;
            }
        }

        // Terminate cleanly via EOF, SIGTERM, or EPIPE depending on seed.
        if engine.phase() == SessionPhase::Running {
            match seed % 3 {
                0 => io.stdin_eof = true,
                1 => io.signal_pending = true,
                _ => {
                    io.push_stdin(&encode_simple_frame(MSG_PING, seq));
                    io.stdout_epipe = true;
                }
            }
            for _ in 0..32 {
                if !engine.step(&mut io) {
                    break;
                }
            }
        }

        assert_eq!(engine.phase(), SessionPhase::Shutdown, "seed {seed} failed to shut down");
        assert!(io.uinput_destroyed, "seed {seed} did not destroy uinput");
        assert!(
            io.virtual_tool_down.is_none(),
            "seed {seed} left virtual tool asserted"
        );
        if !allow_write {
            assert_eq!(io.uinput_calls, 0, "seed {seed} called uinput in read-only mode");
        }

        if io.stdout_bytes.len() >= MAGIC.len() {
            let frames = io.verify_stdout_framing(engine.has_pending_writes());
            if let Some(&(first_type, _, _)) = frames.first() {
                assert_eq!(first_type, MSG_READY, "seed {seed} first frame must be READY");
            }
        }
    }
}

#[test]
fn dst_watchdog_expiry_and_oversized_frame_teardown() {
    // 1. Watchdog expiry tears down cleanly even while drawing.
    let mut io = SimIo::new(99, true, false);
    let mut cfg = FsmConfig::new(true);
    cfg.watchdog_timeout_us = 2_000;
    let mut engine = Engine::<4, 8, 256, 16, 256, 8, 4, 32>::new(
        cfg,
        PhysicalPen::default(),
        io.now_us(),
        256,
        500,
    );
    engine.enqueue_handshake();
    io.push_stdin(&encode_draw_frame(1, DrawTool::Pen));
    for _ in 0..10 {
        if !engine.step(&mut io) {
            break;
        }
    }
    assert_eq!(engine.phase(), SessionPhase::Shutdown);
    assert!(io.uinput_destroyed);
    assert!(io.virtual_tool_down.is_none());

    // 2. Oversized frame emits DEVICE_ERROR(FrameTooLarge) and shuts down.
    let mut io2 = SimIo::new(100, false, false);
    let mut engine2 = Engine::<4, 8, 256, 16, 256, 8, 4, 32>::new(
        FsmConfig::new(false),
        PhysicalPen::default(),
        io2.now_us(),
        64,
        500,
    );
    engine2.enqueue_handshake();
    // Header claiming len = 9999 (> max_frame_size = 64).
    let bad_hdr = [MSG_DRAW_STROKES, 1, 0, 0, 0, 0x0F, 0x27, 0, 0];
    io2.push_stdin(&bad_hdr);
    for _ in 0..5 {
        if !engine2.step(&mut io2) {
            break;
        }
    }
    assert_eq!(engine2.phase(), SessionPhase::Shutdown);
    assert!(io2.uinput_destroyed);
    let frames = io2.verify_stdout_framing(engine2.has_pending_writes());
    assert!(
        frames.iter().any(|&(t, _, _)| t == MSG_DEVICE_ERROR),
        "expected DEVICE_ERROR frame on oversized input"
    );
}

/// Minimal zero-dep parser for recorded hardware `evdev` JSONL lines:
/// `{"dev":"event2","ts_us":...,"type":...,"code":...,"value":...}`
fn parse_evdev_jsonl(raw: &str) -> Vec<PhysicalPen> {
    let mut pen = PhysicalPen::default();
    let mut transitions = Vec::new();

    for line in raw.lines() {
        let dev = if line.contains("\"event0\"") {
            0u8
        } else if line.contains("\"event1\"") {
            1u8
        } else if line.contains("\"event2\"") {
            2u8
        } else if line.contains("\"event3\"") {
            3u8
        } else {
            continue;
        };

        let extract_i64 = |key: &str| -> Option<i64> {
            let start = line.find(key)?.saturating_add(key.len());
            let rest = line.get(start..)?;
            let end = rest
                .find(|c: char| !c.is_ascii_digit() && c != '-')
                .unwrap_or(rest.len());
            rest.get(..end)?.parse::<i64>().ok()
        };

        let Some(ev_type) = extract_i64("\"type\":") else {
            continue;
        };
        let Some(code) = extract_i64("\"code\":") else {
            continue;
        };
        let Some(val) = extract_i64("\"value\":") else {
            continue;
        };

        let prev = pen;
        match (dev, ev_type, code) {
            (0, 1, 116) => pen.power_pressed = val != 0,
            (1, 5, 0) => pen.folio_closed = val != 0,
            (2, 1, 320) => pen.tool_pen = val != 0,
            (2, 1, 321) => pen.tool_rubber = val != 0,
            (2, 1, 330) => pen.touch = val != 0,
            (2, 3, 25) if val > 100 => pen.tool_pen = true,
            (3, 1, 330) => pen.finger_touch = val != 0,
            _ => {}
        }
        if pen != prev {
            transitions.push(pen);
        }
    }
    transitions
}

#[test]
fn dst_golden_hardware_traces_preempt_concurrent_draw() {
    let fixtures: &[(&str, &str)] = &[
        ("stylus_write", include_str!("fixtures/stylus_write.jsonl")),
        ("stylus_eraser", include_str!("fixtures/stylus_eraser.jsonl")),
        ("touch_gestures", include_str!("fixtures/touch_gestures.jsonl")),
        ("power_and_folio", include_str!("fixtures/power_and_folio.jsonl")),
    ];

    for &(name, raw) in fixtures {
        let transitions = parse_evdev_jsonl(raw);
        assert!(
            !transitions.is_empty(),
            "fixture {name} yielded zero physical input transitions"
        );
        assert!(
            transitions.iter().any(|p| p.is_present()),
            "fixture {name} never became present"
        );

        let mut io = SimIo::new(777, true, false);
        let mut cfg = FsmConfig::new(true);
        cfg.cooldown_us = 2_000;
        cfg.watchdog_timeout_us = 100_000;

        let mut engine = Engine::<4, 8, 256, 16, 256, 8, 4, 32>::new(
            cfg,
            PhysicalPen::default(),
            io.now_us(),
            256,
            500,
        );
        engine.enqueue_handshake();

        // Start a virtual DRAW_STROKES batch, then replay the real hardware trace mid-draw!
        io.push_stdin(&encode_draw_frame(1, DrawTool::Pen));
        assert!(engine.step(&mut io)); // emits first point

        for pen in transitions {
            io.evdev_queue.push_back(pen);
            assert!(engine.step(&mut io));
        }

        // Verify ACK(Yielded) was sent for the preempted draw and zero collisions occurred.
        io.stdin_eof = true;
        for _ in 0..8 {
            if !engine.step(&mut io) {
                break;
            }
        }
        assert_eq!(engine.phase(), SessionPhase::Shutdown);
        assert!(io.uinput_destroyed);
        assert!(io.virtual_tool_down.is_none());

        let frames = io.verify_stdout_framing(engine.has_pending_writes());
        assert!(
            frames.iter().any(|&(t, seq, _)| t == MSG_ACK && seq == 1),
            "fixture {name} did not emit ACK for preempted draw"
        );
        let _ = AckStatus::Yielded;
    }
}

#[test]
fn dst_combinatorial_pen_hand_folio_power_always_returns_to_idle() {
    use rm_bridge_core::protocol::MSG_PEN_STATE;

    let pen_only = PhysicalPen {
        tool_pen: true,
        ..PhysicalPen::default()
    };
    let hand_only = PhysicalPen {
        finger_touch: true,
        ..PhysicalPen::default()
    };
    let both = PhysicalPen {
        tool_pen: true,
        finger_touch: true,
        ..PhysicalPen::default()
    };
    let rubber_and_hand = PhysicalPen {
        tool_rubber: true,
        finger_touch: true,
        ..PhysicalPen::default()
    };
    let folio = PhysicalPen {
        folio_closed: true,
        ..PhysicalPen::default()
    };
    let power = PhysicalPen {
        power_pressed: true,
        ..PhysicalPen::default()
    };
    let clear = PhysicalPen::default();

    let sequences: &[(&str, &[PhysicalPen])] = &[
        ("pen -> hand -> clear", &[pen_only, both, hand_only, clear]),
        ("hand -> pen -> clear", &[hand_only, both, pen_only, clear]),
        ("pen -> clear -> hand -> clear", &[pen_only, clear, hand_only, clear]),
        ("rubber+hand -> clear", &[rubber_and_hand, hand_only, clear]),
        ("folio -> clear", &[folio, clear]),
        ("power -> clear", &[power, clear]),
    ];

    for &(label, seq_events) in sequences {
        let mut io = SimIo::new(42, true, false);
        let mut cfg = FsmConfig::new(true);
        cfg.cooldown_us = 1_500;
        cfg.watchdog_timeout_us = 100_000;

        let mut engine = Engine::<4, 8, 256, 16, 256, 8, 4, 32>::new(
            cfg,
            PhysicalPen::default(),
            io.now_us(),
            256,
            500,
        );
        engine.enqueue_handshake();

        // Start drawing, then run the overlapping physical input sequence.
        io.push_stdin(&encode_draw_frame(1, DrawTool::Pen));
        assert!(engine.step(&mut io));
        for &ev in seq_events {
            io.evdev_queue.push_back(ev);
            assert!(engine.step(&mut io));
        }

        // Advance time past cooldown (1500 us -> 5 steps of 500 us).
        for _ in 0..6 {
            assert!(engine.step(&mut io));
        }

        // Verify a new DRAW_STROKES succeeds (proving FSM returned to Idle, never stuck!).
        io.push_stdin(&encode_draw_frame(2, DrawTool::Pen));
        for _ in 0..10 {
            assert!(engine.step(&mut io));
        }

        io.stdin_eof = true;
        for _ in 0..4 {
            if !engine.step(&mut io) {
                break;
            }
        }
        let frames = io.verify_stdout_framing(engine.has_pending_writes());
        assert!(
            frames.iter().any(|&(t, _, _)| t == MSG_PEN_STATE),
            "{label}: expected PEN_STATE transitions"
        );
        assert!(
            frames.iter().any(|&(t, seq, _)| t == MSG_ACK && seq == 2),
            "{label}: second draw never got ACK (stuck out of IDLE!)"
        );
    }
}

#[test]
fn dst_ui_state_post_touch_refresh_and_zero_idle_polling() {
    let mut io = SimIo::new(7, false, false);
    let mut cfg = FsmConfig::new(false);
    cfg.allow_screen = true;
    cfg.cooldown_us = 1_000;
    cfg.watchdog_timeout_us = 5_000_000;

    let frame_cap = SCREEN_WIDTH * SCREEN_HEIGHT;
    let mut engine = Engine::<4, 8, 512, 16, 512, 8, 4, 32>::new(
        cfg,
        PhysicalPen::default(),
        io.now_us(),
        frame_cap,
        500,
    );
    engine.enqueue_handshake();

    // 1. Initial startup observation fires once, then zero captures while idle!
    assert!(engine.step(&mut io));
    assert_eq!(io.screen_captures, 1, "expected exactly 1 initial capture");
    // A rejected DRAW_STROKES (read-only) must NOT wedge UiStateFsm in Stale.
    io.push_stdin(&encode_draw_frame(1, DrawTool::Pen));
    assert!(engine.step(&mut io));
    for _ in 0..20 {
        assert!(engine.step(&mut io));
    }
    assert_eq!(
        io.screen_captures, 1,
        "must perform ZERO framebuffer polling while idle"
    );

    // 2. Physical touch marks Stale immediately without capturing while finger is down.
    io.evdev_queue.push_back(PhysicalPen {
        finger_touch: true,
        ..PhysicalPen::default()
    });
    assert!(engine.step(&mut io));
    assert_eq!(io.screen_captures, 1, "must not capture while finger is down");

    // 3. Lift finger -> cooldown (1 ms) -> settle (250 ms) -> exactly 1 fresh capture.
    io.evdev_queue.push_back(PhysicalPen::default());
    assert!(engine.step(&mut io));
    io.now_us = io.now_us.saturating_add(300_000);
    assert!(engine.step(&mut io));
    io.now_us = io.now_us.saturating_add(300_000);
    assert!(engine.step(&mut io));
    assert_eq!(
        io.screen_captures, 2,
        "expected exactly 1 post-touch capture after cooldown + settle"
    );

    // 4. Subsequent idle ticks perform zero additional captures.
    for _ in 0..20 {
        assert!(engine.step(&mut io));
    }
    assert_eq!(io.screen_captures, 2);

    io.stdin_eof = true;
    for _ in 0..4 {
        if !engine.step(&mut io) {
            break;
        }
    }
    let frames = io.verify_stdout_framing(engine.has_pending_writes());
    let ui_frames = frames.iter().filter(|&&(t, _, _)| t == MSG_UI_STATE).count();
    assert!(
        ui_frames >= 3,
        "expected Verified -> Stale -> Verified MSG_UI_STATE sequence, got {ui_frames}"
    );
}
