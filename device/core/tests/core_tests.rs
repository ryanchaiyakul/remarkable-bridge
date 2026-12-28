//! Unit and integration tests for `rm-bridge-core`.

use rm_bridge_core::coalesce::{CoalesceError, Coalescer};
use rm_bridge_core::fsm::{
    clamp_point, FsmAction, FsmConfig, PhysicalPen, SessionFsm, SessionPhase, UinputAction,
    VirtualPenState, ABS_PRESSURE_MAX, ABS_TILT_MAX, ABS_TILT_MIN, ABS_X_MAX, ABS_Y_MAX,
};
use rm_bridge_core::protocol::{
    classify_host_frame, encode_device_message, encode_draw_strokes_payload, encode_handshake,
    encode_raw_frame, AckStatus, BadBatchPayload, DeviceErrorCode, DeviceMessage, DrawTool,
    FrameDecoder, FrameHeader, FramingError, HostFrame, HostFrameError, PenStateKind, Point,
    PushResult, StrokeBatch, HEADER_SIZE, MAGIC, MSG_ABORT, MSG_DRAW_STROKES, MSG_PING, MSG_READY,
    PROTO_VERSION, READY_FLAG_ALLOW_WRITE,
};
use rm_bridge_core::queue::{OutboundQueue, QueueError};
use rm_bridge_core::ui_fsm::{
    observe_rgb332_screen, observe_screen, ActiveTool, NotebookState, PenBrush, PenColor,
    ToolbarDock, UiEvent, UiState, UiStateFsm, UiStatus, WritableRect, SCREEN_HEIGHT,
    SCREEN_WIDTH,
};

fn make_two_stroke_batch(tool: DrawTool, delay_us: u16) -> StrokeBatch<4, 8> {
    let mut batch = StrokeBatch::<4, 8>::new_empty();
    batch.tool = tool;
    batch.delay_us = delay_us;
    batch.stroke_count = 2;
    batch.point_count = 3;
    if let Some(s0) = batch.stroke_lens.get_mut(0) {
        *s0 = 2;
    }
    if let Some(s1) = batch.stroke_lens.get_mut(1) {
        *s1 = 1;
    }
    if let Some(p0) = batch.points.get_mut(0) {
        *p0 = Point {
            x: 100,
            y: 200,
            pressure: 1000,
            tilt_x: -500,
            tilt_y: 500,
        };
    }
    if let Some(p1) = batch.points.get_mut(1) {
        *p1 = Point {
            x: 150,
            y: 250,
            pressure: 1200,
            tilt_x: 0,
            tilt_y: 0,
        };
    }
    if let Some(p2) = batch.points.get_mut(2) {
        *p2 = Point {
            x: 500,
            y: 600,
            pressure: 900,
            tilt_x: 100,
            tilt_y: -100,
        };
    }
    batch
}

#[test]
fn handshake_encoding() {
    let mut buf = [0u8; 32];
    let n = encode_handshake(true, &mut buf).ok();
    assert_eq!(n, Some(4 + HEADER_SIZE + 2));
    assert_eq!(buf.get(0..4), Some(MAGIC.as_slice()));
    assert_eq!(buf.get(4), Some(&MSG_READY));
    assert_eq!(buf.get(13), Some(&PROTO_VERSION));
    assert_eq!(buf.get(14), Some(&READY_FLAG_ALLOW_WRITE));
}

#[test]
fn device_message_rm_file_encoding() {
    let mut buf = [0u8; 64];
    let msg = DeviceMessage::RmFile {
        rel_path: b"doc/page.rm",
        data: b"hello",
    };
    let written = encode_device_message(&msg, &mut buf).ok();
    assert_eq!(written, Some(HEADER_SIZE + 2 + 11 + 5));
    let mut dec = FrameDecoder::new();
    let mut payload = [0u8; 64];
    let slice = buf.get(..HEADER_SIZE + 18).unwrap_or(&[]);
    let res = dec.push(slice, &mut payload, 64);
    assert_eq!(
        res,
        Ok(PushResult::FrameReady {
            consumed: HEADER_SIZE + 18,
            header: FrameHeader {
                msg_type: 0x03,
                seq: 0,
                len: 18,
            },
        })
    );
    assert_eq!(payload.get(0..2), Some(&11u16.to_le_bytes()[..]));
    assert_eq!(payload.get(2..13), Some(&b"doc/page.rm"[..]));
    assert_eq!(payload.get(13..18), Some(&b"hello"[..]));
}

#[test]
fn streaming_decoder_one_byte_splits_and_multi_frame() {
    let mut wire = [0u8; 64];
    let n1 = encode_raw_frame(MSG_PING, 1, &[], &mut wire).unwrap_or(0);
    let n2 = encode_raw_frame(
        MSG_ABORT,
        2,
        &[],
        wire.get_mut(n1..).unwrap_or(&mut []),
    )
    .unwrap_or(0);
    let total = n1 + n2;

    let mut dec = FrameDecoder::new();
    let mut payload = [0u8; 32];
    let mut frames_seen = 0usize;

    for idx in 0..total {
        let byte = wire.get(idx..idx + 1).unwrap_or(&[]);
        match dec.push(byte, &mut payload, 32) {
            Ok(PushResult::NeedMore { consumed }) => assert_eq!(consumed, 1),
            Ok(PushResult::FrameReady { consumed, header }) => {
                assert_eq!(consumed, 1);
                frames_seen += 1;
                if frames_seen == 1 {
                    assert_eq!(
                        classify_host_frame(header, &[]),
                        Ok(HostFrame::Ping { seq: 1 })
                    );
                } else {
                    assert_eq!(
                        classify_host_frame(header, &[]),
                        Ok(HostFrame::Abort { seq: 2 })
                    );
                }
            }
            Err(e) => assert_eq!(Err::<(), _>(e), Ok(())),
        }
    }
    assert_eq!(frames_seen, 2);
}

#[test]
fn streaming_decoder_rejects_oversized_frame() {
    let mut wire = [0u8; HEADER_SIZE];
    // len = 100, max_frame_size = 16
    let hdr = [MSG_DRAW_STROKES, 1, 0, 0, 0, 100, 0, 0, 0];
    wire.copy_from_slice(&hdr);

    let mut dec = FrameDecoder::new();
    let mut payload = [0u8; 16];
    let res = dec.push(&wire, &mut payload, 16);
    assert_eq!(res, Err(FramingError::FrameTooLarge { len: 100 }));
}

#[test]
fn classify_host_frame_errors() {
    let hdr_zero_seq = FrameHeader {
        msg_type: MSG_PING,
        seq: 0,
        len: 0,
    };
    assert_eq!(
        classify_host_frame(hdr_zero_seq, &[]),
        Err(HostFrameError::BadPayload { seq: 0 })
    );

    let hdr_nonempty_ping = FrameHeader {
        msg_type: MSG_PING,
        seq: 5,
        len: 1,
    };
    assert_eq!(
        classify_host_frame(hdr_nonempty_ping, &[0xAA]),
        Err(HostFrameError::BadPayload { seq: 5 })
    );

    let hdr_unknown = FrameHeader {
        msg_type: 0x99,
        seq: 7,
        len: 0,
    };
    assert_eq!(
        classify_host_frame(hdr_unknown, &[]),
        Err(HostFrameError::UnknownType {
            seq: 7,
            msg_type: 0x99,
        })
    );
}

#[test]
fn draw_strokes_roundtrip_and_malformed_rejection() {
    let orig = make_two_stroke_batch(DrawTool::Pen, 750);
    let mut buf = [0u8; 128];
    let n = encode_draw_strokes_payload(&orig, &mut buf).unwrap_or(0);
    assert_eq!(n, 5 + 2 + 20 + 2 + 10);

    let mut parsed = StrokeBatch::<4, 8>::new_empty();
    assert_eq!(parsed.parse_from_payload(buf.get(..n).unwrap_or(&[])), Ok(()));
    assert_eq!(parsed, orig);

    // Trailing byte must fail.
    let mut bad_trailing = StrokeBatch::<4, 8>::new_empty();
    assert_eq!(
        bad_trailing.parse_from_payload(buf.get(..n + 1).unwrap_or(&[])),
        Err(BadBatchPayload)
    );

    // Invalid tool = 2 must fail.
    if let Some(first) = buf.get_mut(0) {
        *first = 2;
    }
    assert_eq!(
        bad_trailing.parse_from_payload(buf.get(..n).unwrap_or(&[])),
        Err(BadBatchPayload)
    );

    // Zero strokes must fail.
    let zero_strokes = [0u8, 0, 0, 0, 0];
    assert_eq!(
        bad_trailing.parse_from_payload(&zero_strokes),
        Err(BadBatchPayload)
    );
}

#[test]
fn fsm_read_only_blocks_uinput() {
    let mut fsm = SessionFsm::<4, 8>::new(FsmConfig::new(false), PhysicalPen::default(), 0);
    let batch = make_two_stroke_batch(DrawTool::Pen, 500);
    let mut payload = [0u8; 128];
    let n = encode_draw_strokes_payload(&batch, &mut payload).unwrap_or(0);

    let actions = fsm.on_draw_strokes(1, payload.get(..n).unwrap_or(&[]), 100);
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions.get(0),
        Some(FsmAction::SendAck {
            seq: 1,
            status: AckStatus::ReadOnly,
        })
    );
    assert_eq!(fsm.active_virtual_tool(), None);
}

#[test]
fn fsm_multi_stroke_pacing_with_inter_stroke_lift_gap() {
    let mut fsm = SessionFsm::<4, 8>::new(FsmConfig::new(true), PhysicalPen::default(), 0);
    // Request delay_us = 100, should clamp to min_delay_us = 500.
    let batch = make_two_stroke_batch(DrawTool::Pen, 100);
    let mut payload = [0u8; 128];
    let n = encode_draw_strokes_payload(&batch, &mut payload).unwrap_or(0);

    // t = 1000: stroke 0, point 0 emitted immediately.
    let a0 = fsm.on_draw_strokes(10, payload.get(..n).unwrap_or(&[]), 1000);
    assert_eq!(
        a0.get(0),
        Some(FsmAction::Uinput(UinputAction::EmitPoint {
            tool: DrawTool::Pen,
            x: 100,
            y: 200,
            pressure: 1000,
            tilt_x: -500,
            tilt_y: 500,
        }))
    );

    // Concurrent draw while busy -> ACK(Busy).
    let busy = fsm.on_draw_strokes(11, payload.get(..n).unwrap_or(&[]), 1100);
    assert_eq!(
        busy.get(0),
        Some(FsmAction::SendAck {
            seq: 11,
            status: AckStatus::Busy,
        })
    );

    // t = 1500: stroke 0, point 1.
    let a1 = fsm.on_tick(1500);
    assert_eq!(
        a1.get(0),
        Some(FsmAction::Uinput(UinputAction::EmitPoint {
            tool: DrawTool::Pen,
            x: 150,
            y: 250,
            pressure: 1200,
            tilt_x: 0,
            tilt_y: 0,
        }))
    );

    // t = 2000: inter-stroke LiftTouch (keeps BTN_TOOL_PEN asserted, enforces >= 3500 us floor).
    let a2 = fsm.on_tick(2000);
    assert_eq!(a2.get(0), Some(FsmAction::Uinput(UinputAction::LiftTouch)));
    assert_eq!(fsm.on_tick(2500).get(0), None);

    // t = 5500: stroke 1, point 0 (after 3500 us inter-stroke floor).
    let a3 = fsm.on_tick(5500);
    assert_eq!(
        a3.get(0),
        Some(FsmAction::Uinput(UinputAction::EmitPoint {
            tool: DrawTool::Pen,
            x: 500,
            y: 600,
            pressure: 900,
            tilt_x: 100,
            tilt_y: -100,
        }))
    );

    // t = 6000: final LiftAll + ACK(Ok).
    let a4 = fsm.on_tick(6000);
    assert_eq!(
        a4.get(0),
        Some(FsmAction::Uinput(UinputAction::LiftAll {
            tool: DrawTool::Pen,
        }))
    );
    assert_eq!(
        a4.get(1),
        Some(FsmAction::SendAck {
            seq: 10,
            status: AckStatus::Ok,
        })
    );
    assert_eq!(fsm.virtual_state(), VirtualPenState::Idle);
    assert_eq!(fsm.active_virtual_tool(), None);
}

#[test]
fn fsm_physical_pen_preempts_rubber_and_recovers_after_cooldown() {
    let mut cfg = FsmConfig::new(true);
    cfg.cooldown_us = 500_000;
    let mut fsm = SessionFsm::<4, 8>::new(cfg, PhysicalPen::default(), 0);
    let batch = make_two_stroke_batch(DrawTool::Rubber, 500);
    let mut payload = [0u8; 128];
    let n = encode_draw_strokes_payload(&batch, &mut payload).unwrap_or(0);

    let _ = fsm.on_draw_strokes(42, payload.get(..n).unwrap_or(&[]), 1000);
    assert_eq!(fsm.active_virtual_tool(), Some(DrawTool::Rubber));

    // Physical pen hovers -> must release DrawTool::Rubber specifically!
    let pre = fsm.on_physical_pen(
        PhysicalPen {
            tool_pen: true,
            ..PhysicalPen::default()
        },
        1200,
    );
    assert_eq!(
        pre.get(0),
        Some(FsmAction::Uinput(UinputAction::LiftAll {
            tool: DrawTool::Rubber,
        }))
    );
    assert_eq!(
        pre.get(1),
        Some(FsmAction::SendAck {
            seq: 42,
            status: AckStatus::Yielded,
        })
    );
    assert_eq!(pre.get(2), Some(FsmAction::SendPenState(PenStateKind::Active)));
    assert_eq!(fsm.active_virtual_tool(), None);

    // Physical pen leaves -> transitions to Yielded cooldown.
    let leave = fsm.on_physical_pen(PhysicalPen::default(), 2000);
    assert_eq!(
        leave.get(0),
        Some(FsmAction::SendPenState(PenStateKind::Yielded))
    );

    // Drawing during cooldown -> ACK(Yielded).
    let rejected = fsm.on_draw_strokes(43, payload.get(..n).unwrap_or(&[]), 100_000);
    assert_eq!(
        rejected.get(0),
        Some(FsmAction::SendAck {
            seq: 43,
            status: AckStatus::Yielded,
        })
    );

    // Cooldown expires at 2000 + 500_000 = 502_000.
    let recovered = fsm.on_tick(502_000);
    assert_eq!(
        recovered.get(0),
        Some(FsmAction::SendPenState(PenStateKind::Idle))
    );
    assert_eq!(fsm.virtual_state(), VirtualPenState::Idle);
}

#[test]
fn fsm_abort_idempotent_and_active() {
    let mut fsm = SessionFsm::<4, 8>::new(FsmConfig::new(true), PhysicalPen::default(), 0);

    // Idempotent ABORT when idle.
    let idle_abort = fsm.on_abort(1, 100);
    assert_eq!(idle_abort.len(), 1);
    assert_eq!(
        idle_abort.get(0),
        Some(FsmAction::SendAck {
            seq: 1,
            status: AckStatus::Ok,
        })
    );

    // Active ABORT lifts pen and sends Aborted for draw + Ok for abort.
    let batch = make_two_stroke_batch(DrawTool::Pen, 500);
    let mut payload = [0u8; 128];
    let n = encode_draw_strokes_payload(&batch, &mut payload).unwrap_or(0);
    let _ = fsm.on_draw_strokes(2, payload.get(..n).unwrap_or(&[]), 200);

    let active_abort = fsm.on_abort(3, 300);
    assert_eq!(
        active_abort.get(0),
        Some(FsmAction::Uinput(UinputAction::LiftAll {
            tool: DrawTool::Pen,
        }))
    );
    assert_eq!(
        active_abort.get(1),
        Some(FsmAction::SendAck {
            seq: 2,
            status: AckStatus::Aborted,
        })
    );
    assert_eq!(
        active_abort.get(2),
        Some(FsmAction::SendAck {
            seq: 3,
            status: AckStatus::Ok,
        })
    );
}

#[test]
fn fsm_watchdog_and_point_clamping() {
    let clamped = clamp_point(Point {
        x: 60_000,
        y: 60_000,
        pressure: 9999,
        tilt_x: -20_000,
        tilt_y: 20_000,
    });
    assert_eq!(clamped.x, ABS_X_MAX);
    assert_eq!(clamped.y, ABS_Y_MAX);
    assert_eq!(clamped.pressure, ABS_PRESSURE_MAX);
    assert_eq!(clamped.tilt_x, ABS_TILT_MIN);
    assert_eq!(clamped.tilt_y, ABS_TILT_MAX);

    let mut cfg = FsmConfig::new(true);
    cfg.watchdog_timeout_us = 10_000;
    let mut fsm = SessionFsm::<4, 8>::new(cfg, PhysicalPen::default(), 0);
    let pong = fsm.on_ping(1, 5_000);
    assert_eq!(pong.get(0), Some(FsmAction::SendPong { seq: 1 }));
    // At 14_999 (9_999 us since last ping): still running.
    assert!(fsm.on_tick(14_999).is_empty());
    // At 15_000 (10_000 us since last ping): shuts down.
    let shut = fsm.on_tick(15_000);
    assert_eq!(shut.get(0), Some(FsmAction::Shutdown));
    assert_eq!(fsm.phase(), SessionPhase::Shutdown);
}

#[test]
fn outbound_queue_priority_and_mid_frame_safety() {
    let mut q = OutboundQueue::<32, 4, 32, 4>::new();
    assert!(q.is_empty());

    assert_eq!(q.push_bulk(b"BULK_FRAME"), Ok(()));
    // Start draining bulk frame partially (4 bytes).
    let s1 = q.peek_write_slice();
    assert_eq!(s1, b"BULK_FRAME");
    q.advance_written(4);

    // Push a high-priority control frame while bulk is mid-flight.
    let mut err_buf = [0u8; 16];
    let n = encode_device_message(
        &DeviceMessage::DeviceError(DeviceErrorCode::InotifyOverflow),
        &mut err_buf,
    )
    .unwrap_or(0);
    let ctrl_frame = err_buf.get(..n).unwrap_or(&[]);
    assert_eq!(q.push_control(ctrl_frame), Ok(()));

    // Must finish remaining 6 bytes of bulk frame before switching to control!
    assert_eq!(q.peek_write_slice(), b"_FRAME");
    q.advance_written(6);

    // Now control frame is served immediately.
    assert_eq!(q.peek_write_slice(), ctrl_frame);
    q.advance_written(ctrl_frame.len());
    assert!(q.is_empty());

    // Oversized push rejected atomically.
    assert_eq!(q.push_control(&[0u8; 33]), Err(QueueError::Full));
}

#[test]
fn coalescer_dedup_debounce_and_capacity() {
    let mut c = Coalescer::<2, 32>::new();
    assert!(c.is_empty());

    assert_eq!(c.record(b"a/1.rm", 100, 50), Ok(()));
    assert_eq!(c.record(b"b/2.rm", 110, 50), Ok(()));
    assert_eq!(c.len(), 2);

    // Refresh existing path extends its deadline without needing a new slot.
    assert_eq!(c.record(b"a/1.rm", 140, 50), Ok(()));
    assert_eq!(c.next_deadline_us(), Some(160));

    // Third distinct path rejected when full.
    assert_eq!(c.record(b"c/3.rm", 145, 50), Err(CoalesceError::Full));

    let mut out = [0u8; 32];
    assert_eq!(c.pop_ready(159, &mut out), None);
    // b/2.rm is ready at 160 before a/1.rm (ready at 190).
    let len1 = c.pop_ready(160, &mut out);
    assert_eq!(len1, Some(6));
    assert_eq!(out.get(..6), Some(&b"b/2.rm"[..]));

    let len2 = c.pop_ready(190, &mut out);
    assert_eq!(len2, Some(6));
    assert_eq!(out.get(..6), Some(&b"a/1.rm"[..]));
    assert!(c.is_empty());
}

#[test]
fn ui_fsm_transitions_and_safety_invariants() {
    let mut fsm = UiStateFsm::new();
    assert_eq!(fsm.status(), UiStatus::Unknown);
    assert!(!fsm.can_draw());

    let valid_rect = WritableRect {
        x0: 20,
        y0: 56,
        x1: 790,
        y1: 1016,
    };

    // OffNotebook blocks drawing.
    fsm.step(UiEvent::FrameObserved(UiState::OffNotebook));
    assert!(!fsm.can_draw());

    // OnNotebook with Pen1 + no drawer allows drawing.
    let pen1_nb = NotebookState {
        toolbar_open: true,
        toolbar_dock: ToolbarDock::Bottom,
        zoomed: false,
        drawer_open: false,
        active_tool: ActiveTool::Pen1,
        pen1_color: PenColor::Black,
        pen2_color: PenColor::Yellow,
        pen1_brush: PenBrush::Fineliner,
        pen2_brush: PenBrush::Highlighter,
        writable_rect: valid_rect,
    };
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(pen1_nb)));
    assert!(fsm.can_draw());

    // Physical input immediately marks Stale and blocks drawing.
    assert_eq!(
        fsm.step(UiEvent::PhysicalInput),
        UiStatus::Stale(Some(UiState::OnNotebook(pen1_nb)))
    );
    assert!(!fsm.can_draw());

    // Drawer open blocks drawing.
    let mut drawer_nb = pen1_nb;
    drawer_nb.drawer_open = true;
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(drawer_nb)));
    assert!(!fsm.can_draw());

    // Detect-only tools (Text, Eraser, Selection, Layers) block drawing.
    for tool in [
        ActiveTool::Text,
        ActiveTool::Eraser,
        ActiveTool::Selection,
        ActiveTool::Layers,
    ] {
        let mut nb = pen1_nb;
        nb.active_tool = tool;
        fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(nb)));
        assert!(!fsm.can_draw());
    }

    // Collapsing toolbar after Pen1 persists Pen1 + colors and allows drawing.
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(pen1_nb)));
    let collapsed = NotebookState {
        toolbar_open: false,
        toolbar_dock: ToolbarDock::None,
        zoomed: false,
        drawer_open: false,
        active_tool: ActiveTool::Unknown,
        pen1_color: PenColor::Unknown,
        pen2_color: PenColor::Unknown,
        pen1_brush: PenBrush::Unknown,
        pen2_brush: PenBrush::Unknown,
        writable_rect: WritableRect {
            x0: 20,
            y0: 20,
            x1: 790,
            y1: 1060,
        },
    };
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(collapsed)));
    assert!(fsm.can_draw());
    if let UiStatus::Verified(UiState::OnNotebook(merged)) = fsm.status() {
        assert_eq!(merged.active_tool, ActiveTool::Pen1);
        assert_eq!(merged.pen1_color, PenColor::Black);
        assert_eq!(merged.pen2_color, PenColor::Yellow);
    }

    // Collapsing toolbar after Eraser persists Eraser and keeps can_draw == false!
    let mut eraser_nb = pen1_nb;
    eraser_nb.active_tool = ActiveTool::Eraser;
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(eraser_nb)));
    fsm.step(UiEvent::FrameObserved(UiState::OnNotebook(collapsed)));
    assert!(!fsm.can_draw());
}

#[test]
fn observe_screen_matches_all_fixture_snapshots() {
    use std::path::PathBuf;
    use std::process::Command;

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from);
    let Some(root) = repo_root else {
        return;
    };
    let manifest_path = root.join("fixtures/snapshots/manifest.json");
    if !manifest_path.is_file() {
        return;
    }

    // Decode all fixture PNGs via stdlib-only python3 (zero Rust crate deps).
    let py_script = r#"
import json, struct, sys, zlib
from pathlib import Path

def rgb332_to_rgb(px):
    return (((px >> 5) & 7) * 255 // 7, ((px >> 2) & 7) * 255 // 7, (px & 3) * 255 // 3)

REV = {rgb332_to_rgb(b): b for b in range(256)}

def decode_png(path):
    data = path.read_bytes()
    pos, w, h, ct, idat = 8, 0, 0, 0, bytearray()
    while pos < len(data):
        ln, tag = struct.unpack('>I4s', data[pos:pos+8])
        chunk = data[pos+8:pos+8+ln]
        pos += 12 + ln
        if tag == b'IHDR': w, h, _bd, ct, *_ = struct.unpack('>IIBBBBB', chunk)
        elif tag == b'IDAT': idat.extend(chunk)
    raw = zlib.decompress(bytes(idat))
    bpp = 1 if ct == 0 else (3 if ct == 2 else 4)
    stride = w * bpp
    gray, rgb, exact, prev = bytearray(w*h), (bytearray(w*h) if bpp >= 3 else None), bpp >= 3, bytes(stride)
    for y in range(h):
        ft = raw[y*(stride+1)]
        row = bytearray(raw[y*(stride+1)+1:(y+1)*(stride+1)])
        if ft == 1:
            for i in range(bpp, stride): row[i] = (row[i] + row[i-bpp]) & 0xff
        elif ft == 2:
            for i in range(stride): row[i] = (row[i] + prev[i]) & 0xff
        elif ft == 3:
            for i in range(stride):
                a = row[i-bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 0xff
        elif ft == 4:
            for i in range(stride):
                a = row[i-bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i-bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p-a), abs(p-b), abs(p-c)
                row[i] = (row[i] + (a if (pa <= pb and pa <= pc) else (b if pb <= pc else c))) & 0xff
        prev = bytes(row)
        off = y * w
        if bpp == 1:
            gray[off:off+w] = row
        else:
            for x in range(w):
                r, g, bv = row[x*bpp], row[x*bpp+1], row[x*bpp+2]
                gray[off+x] = (r*77 + g*150 + bv*29) >> 8
                m = REV.get((r, g, bv))
                if m is None: exact = False; m = 0
                rgb[off+x] = m
    return bytes(gray), (bytes(rgb) if exact else b'')

snap_dir = Path(sys.argv[1])
manifest = json.loads((snap_dir / 'manifest.json').read_text())['snapshots']
out = sys.stdout.buffer
out.write(struct.pack('<I', len(manifest)))
for entry in manifest:
    exp = entry['expected']
    gray, rgb = decode_png(snap_dir / entry['file'])
    meta = json.dumps({'file': entry['file'], 'expected': exp}).encode()
    out.write(struct.pack('<III', len(meta), len(gray), len(rgb)))
    out.write(meta)
    out.write(gray)
    out.write(rgb)
"#;

    let output = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .arg(root.join("fixtures/snapshots"))
        .output();
    let Ok(out) = output else {
        return;
    };
    assert!(out.status.success(), "python3 fixture decoder failed");
    let buf = out.stdout;
    let cnt_opt = buf.get(0..4).and_then(|s| <[u8; 4]>::try_from(s).ok());
    assert!(cnt_opt.is_some(), "missing count header");
    let Some(cnt_bytes) = cnt_opt else {
        return;
    };
    let count = u32::from_le_bytes(cnt_bytes) as usize;
    assert!(count >= 26);

    let mut pos = 4usize;
    for _ in 0..count {
        let hdr_opt = buf.get(pos..pos + 12);
        assert!(hdr_opt.is_some(), "truncated header");
        let Some(hdr) = hdr_opt else {
            return;
        };
        pos += 12;
        let meta_len = hdr
            .get(0..4)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0) as usize;
        let gray_len = hdr
            .get(4..8)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0) as usize;
        let rgb_len = hdr
            .get(8..12)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0) as usize;

        let meta_str = buf
            .get(pos..pos + meta_len)
            .and_then(|s| core::str::from_utf8(s).ok())
            .unwrap_or("");
        pos += meta_len;
        let gray = buf.get(pos..pos + gray_len).unwrap_or(&[]);
        pos += gray_len;
        let rgb = buf.get(pos..pos + rgb_len).unwrap_or(&[]);
        pos += rgb_len;

        assert_eq!(gray.len(), SCREEN_WIDTH * SCREEN_HEIGHT);
        let state = observe_screen(gray, if rgb.is_empty() { None } else { Some(rgb) });
        if !rgb.is_empty() {
            assert_eq!(
                observe_rgb332_screen(rgb),
                state,
                "observe_rgb332_screen diverged from observe_screen for {meta_str}"
            );
        }

        let expect_nb = meta_str.contains("\"notebook_open\": true");
        if !expect_nb {
            assert_eq!(state, UiState::OffNotebook, "expected OffNotebook for {meta_str}");
            continue;
        }
        assert!(
            matches!(state, UiState::OnNotebook(_)),
            "expected OnNotebook for {meta_str}, got {state:?}"
        );
        let UiState::OnNotebook(nb) = state else {
            continue;
        };

        if meta_str.contains("\"toolbar_open\": true") {
            assert!(nb.toolbar_open, "toolbar_open mismatch for {meta_str}");
        } else if meta_str.contains("\"toolbar_open\": false") {
            assert!(!nb.toolbar_open, "toolbar_open mismatch for {meta_str}");
        }
        if meta_str.contains("\"toolbar_dock\": \"bottom\"") {
            assert_eq!(nb.toolbar_dock, ToolbarDock::Bottom, "dock mismatch for {meta_str}");
        } else if meta_str.contains("\"toolbar_dock\": \"right\"") {
            assert_eq!(nb.toolbar_dock, ToolbarDock::Right, "dock mismatch for {meta_str}");
        } else if meta_str.contains("\"toolbar_dock\": \"none\"") {
            assert_eq!(nb.toolbar_dock, ToolbarDock::None, "dock mismatch for {meta_str}");
        }
        if meta_str.contains("\"zoomed\": true") {
            assert!(nb.zoomed, "zoomed mismatch for {meta_str}");
        } else if meta_str.contains("\"zoomed\": false") {
            assert!(!nb.zoomed, "zoomed mismatch for {meta_str}");
        }
        if meta_str.contains("\"drawer_open\": true") {
            assert!(nb.drawer_open, "drawer_open mismatch for {meta_str}");
        } else if meta_str.contains("\"drawer_open\": false") {
            assert!(!nb.drawer_open, "drawer_open mismatch for {meta_str}");
        }

        let tool_pairs = [
            ("\"active_tool\": \"pen1\"", ActiveTool::Pen1),
            ("\"active_tool\": \"pen2\"", ActiveTool::Pen2),
            ("\"active_tool\": \"text\"", ActiveTool::Text),
            ("\"active_tool\": \"eraser\"", ActiveTool::Eraser),
            ("\"active_tool\": \"selection\"", ActiveTool::Selection),
            ("\"active_tool\": \"layers\"", ActiveTool::Layers),
            ("\"active_tool\": \"unknown\"", ActiveTool::Unknown),
        ];
        for (needle, exp_tool) in tool_pairs {
            if meta_str.contains(needle) {
                assert_eq!(nb.active_tool, exp_tool, "active_tool mismatch for {meta_str}");
            }
        }

        let color_pairs = [
            ("black", PenColor::Black),
            ("gray", PenColor::Gray),
            ("yellow", PenColor::Yellow),
            ("red", PenColor::Red),
            ("green", PenColor::Green),
            ("blue", PenColor::Blue),
            ("magenta", PenColor::Magenta),
            ("cyan", PenColor::Cyan),
        ];
        for (cname, exp_c) in color_pairs {
            let p1 = format!("\"pen1_color\": \"{cname}\"");
            if meta_str.contains(&p1) {
                assert_eq!(nb.pen1_color, exp_c, "pen1_color mismatch for {meta_str}");
            }
            let p2 = format!("\"pen2_color\": \"{cname}\"");
            if meta_str.contains(&p2) {
                assert_eq!(nb.pen2_color, exp_c, "pen2_color mismatch for {meta_str}");
            }
        }

        let brush_pairs = [
            ("ballpoint", PenBrush::Ballpoint),
            ("fineliner", PenBrush::Fineliner),
            ("highlighter", PenBrush::Highlighter),
            ("marker", PenBrush::Marker),
            ("pencil", PenBrush::Pencil),
            ("mechanical_pencil", PenBrush::MechanicalPencil),
            ("paintbrush", PenBrush::Paintbrush),
            ("calligraphy", PenBrush::Calligraphy),
            ("shader", PenBrush::Shader),
        ];
        for (bname, exp_b) in brush_pairs {
            let b1 = format!("\"pen1_brush\": \"{bname}\"");
            if meta_str.contains(&b1) {
                assert_eq!(nb.pen1_brush, exp_b, "pen1_brush mismatch for {meta_str}");
            }
            let b2 = format!("\"pen2_brush\": \"{bname}\"");
            if meta_str.contains(&b2) {
                assert_eq!(nb.pen2_brush, exp_b, "pen2_brush mismatch for {meta_str}");
            }
        }
    }
}
