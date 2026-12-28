//! Kani formal verification proof harnesses for `rm-bridge-core`.
//!
//! Run with `cargo kani --manifest-path device/Cargo.toml -p rm-bridge-core`.

use crate::coalesce::Coalescer;
use crate::fsm::{
    clamp_point, FsmAction, FsmConfig, PhysicalPen, SessionFsm, SessionPhase, UinputAction,
    ABS_PRESSURE_MAX, ABS_TILT_MAX, ABS_TILT_MIN, ABS_X_MAX, ABS_Y_MAX,
};
use crate::protocol::{
    decode_rle_gray, encode_device_message, encode_rle_gray, AckStatus, DeviceErrorCode,
    DeviceMessage, DrawTool, FrameDecoder, PenStateKind, Point, PushResult, StrokeBatch,
    HEADER_SIZE, MSG_ACK, MSG_DEVICE_ERROR, MSG_PEN_STATE, MSG_PONG, MSG_READY,
};
use crate::queue::OutboundQueue;
use crate::ui_fsm::{
    ActiveTool, NotebookState, PenBrush, PenColor, ToolbarDock, UiEvent, UiState, UiStateFsm,
    UiStatus, WritableRect,
};

#[kani::proof]
#[kani::unwind(4)]
fn proof_draw_strokes_parse_no_panic() {
    let payload: [u8; 18] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= payload.len());
    let mut batch = StrokeBatch::<2, 2>::new_empty();
    if let Some(slice) = payload.get(..len) {
        let _ = batch.parse_from_payload(slice);
    }
}

#[kani::proof]
#[kani::unwind(18)]
fn proof_frame_decoder_push_no_panic() {
    let input: [u8; 16] = kani::any();
    let split: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= input.len());
    kani::assume(split <= len);
    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 16];
    if let Some(first) = input.get(..split) {
        let _ = dec.push(first, &mut buf, 16);
    }
    if let Some(second) = input.get(split..len) {
        let _ = dec.push(second, &mut buf, 16);
    }
}

#[kani::proof]
#[kani::unwind(16)]
fn proof_device_message_codec_roundtrip() {
    let kind: u8 = kani::any();
    let seq: u32 = kani::any();
    let mut wire = [0u8; 32];

    let (expected_type, expected_seq, expected_len, written) = match kind % 5 {
        0 => {
            let pv: u8 = kani::any();
            let fl: u8 = kani::any();
            let res = encode_device_message(
                &DeviceMessage::Ready {
                    proto_version: pv,
                    flags: fl,
                },
                &mut wire,
            );
            (MSG_READY, 0u32, 2u32, res)
        }
        1 => {
            let st = match kani::any::<u8>() % 3 {
                0 => PenStateKind::Idle,
                1 => PenStateKind::Active,
                _ => PenStateKind::Yielded,
            };
            let res = encode_device_message(&DeviceMessage::PenState(st), &mut wire);
            (MSG_PEN_STATE, 0u32, 1u32, res)
        }
        2 => {
            let status = match kani::any::<u8>() % 7 {
                0 => AckStatus::Ok,
                1 => AckStatus::Busy,
                2 => AckStatus::Yielded,
                3 => AckStatus::Aborted,
                4 => AckStatus::ReadOnly,
                5 => AckStatus::BadPayload,
                _ => AckStatus::UnknownType,
            };
            let res = encode_device_message(&DeviceMessage::Ack { seq, status }, &mut wire);
            (MSG_ACK, seq, 1u32, res)
        }
        3 => {
            let res = encode_device_message(&DeviceMessage::Pong { seq }, &mut wire);
            (MSG_PONG, seq, 0u32, res)
        }
        _ => {
            let code = match kani::any::<u8>() % 4 {
                0 => DeviceErrorCode::FrameTooLarge,
                1 => DeviceErrorCode::FileTooLarge,
                2 => DeviceErrorCode::InotifyOverflow,
                _ => DeviceErrorCode::AlreadyRunning,
            };
            let res = encode_device_message(&DeviceMessage::DeviceError(code), &mut wire);
            (MSG_DEVICE_ERROR, 0u32, 1u32, res)
        }
    };

    assert!(written.is_ok());
    if let Ok(n) = written {
        assert_eq!(n, HEADER_SIZE + expected_len as usize);
        let mut dec = FrameDecoder::new();
        let mut payload = [0u8; 16];
        if let Some(frame_bytes) = wire.get(..n) {
            let decoded = dec.push(frame_bytes, &mut payload, 16);
            assert!(matches!(
                decoded,
                Ok(PushResult::FrameReady { consumed, header })
                if consumed == n
                    && header.msg_type == expected_type
                    && header.seq == expected_seq
                    && header.len == expected_len
            ));
        }
    }
}

#[kani::proof]
fn proof_clamp_point_in_bounds() {
    let pt = Point {
        x: kani::any(),
        y: kani::any(),
        pressure: kani::any(),
        tilt_x: kani::any(),
        tilt_y: kani::any(),
    };
    let c = clamp_point(pt);
    assert!(c.x <= ABS_X_MAX);
    assert!(c.y <= ABS_Y_MAX);
    assert!(c.pressure <= ABS_PRESSURE_MAX);
    assert!(c.tilt_x >= ABS_TILT_MIN && c.tilt_x <= ABS_TILT_MAX);
    assert!(c.tilt_y >= ABS_TILT_MIN && c.tilt_y <= ABS_TILT_MAX);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_read_only_never_emits_uinput() {
    let init_pen = PhysicalPen {
        tool_pen: kani::any(),
        tool_rubber: kani::any(),
        touch: kani::any(),
        finger_touch: kani::any(),
        folio_closed: kani::any(),
        power_pressed: kani::any(),
    };
    let mut fsm = SessionFsm::<2, 2>::new(FsmConfig::new(false), init_pen, 0);
    let payload: [u8; 18] = kani::any();
    let seq: u32 = kani::any();
    let now: u64 = kani::any();

    let actions = fsm.on_draw_strokes(seq, &payload, now);
    for idx in 0..4 {
        if let Some(act) = actions.get(idx) {
            assert!(!matches!(act, FsmAction::Uinput(_)));
        }
    }
    let tick_actions = fsm.on_tick(now.saturating_add(1000));
    for idx in 0..4 {
        if let Some(act) = tick_actions.get(idx) {
            assert!(!matches!(act, FsmAction::Uinput(_)));
        }
    }
    assert!(fsm.active_virtual_tool().is_none());
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_physical_pen_always_yields_and_lifts_exact_tool() {
    let mut fsm = SessionFsm::<2, 2>::new(FsmConfig::new(true), PhysicalPen::default(), 0);
    let is_rubber: bool = kani::any();
    let expected_tool = if is_rubber {
        DrawTool::Rubber
    } else {
        DrawTool::Pen
    };

    let mut payload = [0u8; 27];
    if let Some(slot) = payload.get_mut(0) {
        *slot = expected_tool as u8;
    }
    if let Some(slot) = payload.get_mut(1) {
        *slot = 0xF4;
    }
    if let Some(slot) = payload.get_mut(2) {
        *slot = 0x01;
    }
    if let Some(slot) = payload.get_mut(3) {
        *slot = 1;
    }
    if let Some(slot) = payload.get_mut(5) {
        *slot = 2;
    }
    let _ = fsm.on_draw_strokes(1, &payload, 100);
    assert_eq!(fsm.active_virtual_tool(), Some(expected_tool));

    let pen = PhysicalPen {
        tool_pen: kani::any(),
        tool_rubber: kani::any(),
        touch: kani::any(),
        finger_touch: kani::any(),
        folio_closed: kani::any(),
        power_pressed: kani::any(),
    };
    kani::assume(pen.is_present());

    let actions = fsm.on_physical_pen(pen, 200);
    assert!(fsm.active_virtual_tool().is_none());
    let mut saw_exact_lift = false;
    let mut saw_yielded_ack = false;
    for idx in 0..4 {
        if let Some(act) = actions.get(idx) {
            if act == FsmAction::Uinput(UinputAction::LiftAll { tool: expected_tool }) {
                saw_exact_lift = true;
            }
            if act
                == (FsmAction::SendAck {
                    seq: 1,
                    status: AckStatus::Yielded,
                })
            {
                saw_yielded_ack = true;
            }
        }
    }
    assert!(saw_exact_lift && saw_yielded_ack);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_disconnect_always_shuts_down_and_lifts() {
    let mut fsm = SessionFsm::<2, 2>::new(FsmConfig::new(true), PhysicalPen::default(), 0);
    let is_rubber: bool = kani::any();
    let expected_tool = if is_rubber {
        DrawTool::Rubber
    } else {
        DrawTool::Pen
    };
    let mut payload = [0u8; 27];
    if let Some(slot) = payload.get_mut(0) {
        *slot = expected_tool as u8;
    }
    if let Some(slot) = payload.get_mut(1) {
        *slot = 0xF4;
    }
    if let Some(slot) = payload.get_mut(2) {
        *slot = 0x01;
    }
    if let Some(slot) = payload.get_mut(3) {
        *slot = 1;
    }
    if let Some(slot) = payload.get_mut(5) {
        *slot = 2;
    }
    let _ = fsm.on_draw_strokes(1, &payload, 100);

    let actions = fsm.on_disconnect();
    assert_eq!(fsm.phase(), SessionPhase::Shutdown);
    assert!(fsm.active_virtual_tool().is_none());
    let mut saw_lift = false;
    let mut saw_shutdown = false;
    for idx in 0..4 {
        if let Some(act) = actions.get(idx) {
            if act == FsmAction::Uinput(UinputAction::LiftAll { tool: expected_tool }) {
                saw_lift = true;
            }
            if act == FsmAction::Shutdown {
                saw_shutdown = true;
            }
        }
    }
    assert!(saw_lift && saw_shutdown);
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_outbound_queue_never_interleaves_mid_frame() {
    let mut q = OutboundQueue::<8, 2, 8, 2>::new();
    let bulk: [u8; 4] = [0xB1, 0xB2, 0xB3, 0xB4];
    let ctrl: [u8; 2] = [0xC1, 0xC2];

    assert!(q.push_bulk(&bulk).is_ok());

    let partial: usize = kani::any();
    kani::assume(partial >= 1 && partial <= 3);

    let first = q.peek_write_slice();
    assert_eq!(first, &bulk);
    q.advance_written(partial);

    // Enqueue high-priority control frame while bulk is mid-write.
    assert!(q.push_control(&ctrl).is_ok());

    // Remaining bytes MUST still come from the bulk frame, never control.
    let rest = q.peek_write_slice();
    assert_eq!(rest.len(), 4 - partial);
    if let Some(expected_rest) = bulk.get(partial..) {
        assert_eq!(rest, expected_rest);
    }
    q.advance_written(4 - partial);

    // Once bulk finishes, control frame is served intact.
    assert_eq!(q.peek_write_slice(), &ctrl);
    q.advance_written(2);
    assert!(q.is_empty());
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_coalescer_capacity_and_dedup() {
    let mut c = Coalescer::<2, 4>::new();
    let p1: [u8; 2] = kani::any();
    let p2: [u8; 2] = kani::any();
    let t1: u64 = kani::any();
    let t2: u64 = kani::any();

    assert!(c.record(&p1, t1, 50).is_ok());
    assert!(c.record(&p2, t2, 50).is_ok());
    assert!(c.len() <= 2);

    // Re-recording p1 must succeed and never increase len past 2.
    assert!(c.record(&p1, t2, 50).is_ok());
    assert!(c.len() <= 2);
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_rle_gray_roundtrip_and_no_panic() {
    let src: [u8; 8] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= src.len());
    let mut rle = [0u8; 16];
    let mut dec = [0u8; 8];
    if let Some(input) = src.get(..len) {
        let enc_res = encode_rle_gray(input, &mut rle);
        assert!(enc_res.is_ok());
        if let Ok(rle_len) = enc_res {
            if let Some(rle_slice) = rle.get(..rle_len) {
                let dec_res = decode_rle_gray(rle_slice, &mut dec);
                assert_eq!(dec_res, Ok(len));
                assert_eq!(dec.get(..len), Some(input));
            }
        }
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_capture_screen_disabled_never_captures() {
    let mut fsm = SessionFsm::<2, 2>::new(FsmConfig::new(false), PhysicalPen::default(), 0);
    let seq: u32 = kani::any();
    let fmt: u8 = kani::any();
    let now: u64 = kani::any();
    let actions = fsm.on_capture_screen(seq, fmt, now);
    for idx in 0..4 {
        if let Some(act) = actions.get(idx) {
            assert!(!matches!(act, FsmAction::CaptureScreen { .. }));
        }
    }
    assert_eq!(
        actions.get(0),
        Some(FsmAction::SendAck {
            seq,
            status: AckStatus::ReadOnly,
        })
    );
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_ui_fsm_safety_and_invalidation() {
    let mut fsm = UiStateFsm::new();
    // Initial Unknown state can never draw.
    assert!(!fsm.can_draw());

    let toolbar_open: bool = kani::any();
    let drawer_open: bool = kani::any();
    let zoomed: bool = kani::any();
    let dock = match kani::any::<u8>() % 3 {
        0 => ToolbarDock::None,
        1 => ToolbarDock::Right,
        _ => ToolbarDock::Bottom,
    };
    let tool = match kani::any::<u8>() % 7 {
        0 => ActiveTool::Unknown,
        1 => ActiveTool::Pen1,
        2 => ActiveTool::Pen2,
        3 => ActiveTool::Text,
        4 => ActiveTool::Eraser,
        5 => ActiveTool::Selection,
        _ => ActiveTool::Layers,
    };
    let rect = WritableRect {
        x0: kani::any(),
        y0: kani::any(),
        x1: kani::any(),
        y1: kani::any(),
    };

    let nb = NotebookState {
        toolbar_open,
        toolbar_dock: dock,
        zoomed,
        drawer_open,
        active_tool: tool,
        pen1_color: PenColor::Black,
        pen2_color: PenColor::Yellow,
        pen1_brush: PenBrush::Fineliner,
        pen2_brush: PenBrush::Highlighter,
        writable_rect: rect,
    };
    let state = if kani::any::<bool>() {
        UiState::OffNotebook
    } else {
        UiState::OnNotebook(nb)
    };

    fsm.step(UiEvent::FrameObserved(state));
    if fsm.can_draw() {
        // Must be OnNotebook, no drawer, valid rect, and never a detect-only tool.
        assert!(matches!(state, UiState::OnNotebook(_)));
        assert!(!drawer_open);
        assert!(rect.is_valid());
        assert!(!matches!(
            tool,
            ActiveTool::Text | ActiveTool::Eraser | ActiveTool::Selection | ActiveTool::Layers
        ));
        assert!(!toolbar_open || matches!(tool, ActiveTool::Pen1 | ActiveTool::Pen2));
    }

    // Any physical input immediately invalidates Verified -> Stale and blocks drawing.
    let after_touch = fsm.step(UiEvent::PhysicalInput);
    assert!(matches!(after_touch, UiStatus::Stale(Some(_))));
    assert!(!fsm.can_draw());

    // Host action on Stale keeps it Stale and blocks drawing.
    let after_host = fsm.step(UiEvent::HostAction);
    assert!(matches!(after_host, UiStatus::Stale(Some(_))));
    assert!(!fsm.can_draw());
}
