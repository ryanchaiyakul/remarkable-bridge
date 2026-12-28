#![no_main]

use libfuzzer_sys::fuzz_target;
use rm_bridge_core::fsm::{
    FsmAction, FsmConfig, PhysicalPen, SessionFsm, SessionPhase, UinputAction,
};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let allow_write = (data[0] & 1) != 0;
    let mut fsm = SessionFsm::<8, 32>::new(FsmConfig::new(allow_write), PhysicalPen::default(), 0);
    let mut now_us: u64 = 0;
    let mut seq: u32 = 1;
    let mut idx = 1usize;

    while idx < data.len() {
        let op = data[idx];
        idx += 1;
        now_us = now_us.saturating_add(u64::from(op) * 100);

        let was_shutdown = fsm.phase() == SessionPhase::Shutdown;
        let actions = match op % 7 {
            0 => {
                let s = seq;
                seq = seq.saturating_add(1);
                fsm.on_ping(s, now_us)
            }
            1 => {
                let s = seq;
                seq = seq.saturating_add(1);
                let take = usize::from(data.get(idx).copied().unwrap_or(0) % 48);
                let end = (idx + take).min(data.len());
                let payload = &data[idx..end];
                idx = end;
                fsm.on_draw_strokes(s, payload, now_us)
            }
            2 => {
                let s = seq;
                seq = seq.saturating_add(1);
                fsm.on_abort(s, now_us)
            }
            3 => {
                let bits = data.get(idx).copied().unwrap_or(0);
                idx = (idx + 1).min(data.len());
                let pen = PhysicalPen {
                    tool_pen: (bits & 1) != 0,
                    tool_rubber: (bits & 2) != 0,
                    touch: (bits & 4) != 0,
                    finger_touch: (bits & 8) != 0,
                    folio_closed: (bits & 16) != 0,
                    power_pressed: (bits & 32) != 0,
                };
                fsm.on_physical_pen(pen, now_us)
            }
            4 => fsm.on_tick(now_us),
            5 => {
                let s = seq;
                seq = seq.saturating_add(1);
                fsm.on_unknown_type(s, now_us)
            }
            _ => fsm.on_disconnect(),
        };

        // Core safety invariants checked on EVERY single transition:
        if was_shutdown {
            assert!(actions.is_empty());
        }
        for act in actions.iter() {
            if !allow_write {
                assert!(!matches!(act, FsmAction::Uinput(_)));
            }
            if fsm.physical_pen().is_present() {
                assert!(!matches!(
                    act,
                    FsmAction::Uinput(UinputAction::EmitPoint { .. })
                ));
            }
        }
        if fsm.phase() == SessionPhase::Shutdown {
            assert!(fsm.active_virtual_tool().is_none());
        }
    }
});
