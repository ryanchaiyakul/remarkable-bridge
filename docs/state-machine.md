# Formal State Machines

`remarkable-bridge` uses two formally verified, `#![no_std]` state machines in `device/core/` to guarantee that virtual stylus strokes never collide with human input and never draw over blocked UI states.

---

## 1. UI State Machine (`UiStateFsm`)

`device/core/src/ui_fsm.rs` tracks what the tablet is showing while avoiding continuous `/dev/fb0` polling. Everything outside a notebook page (My Files, Settings, Page Overview, Sleep) collapses into `OffNotebook`; rich UI state is tracked only while `OnNotebook`.

```mermaid
stateDiagram-v2
    [*] --> Unknown
    Unknown --> Verified: FrameObserved(state)
    Verified --> Stale: PhysicalInput / HostAction
    Stale --> Verified: FrameObserved(state)

    state Verified {
        [*] --> OffNotebook
        OffNotebook --> OnNotebook: close_x OR bottom_collapsed_circle
        OnNotebook --> OffNotebook: neither visible
    }
```

### Inside `OnNotebook`

| Field | Values | Notes |
| --- | --- | --- |
| `toolbar_dock` | `None`, `Right`, `Bottom` | Fixed 56 px edge strips in `810×1080` portrait coordinates |
| `toolbar_open` | `bool` | `false` when collapsed (only corner/bottom-left toggle circle visible) |
| `active_tool` | `Pen1`, `Pen2`, `Text`, `Eraser`, `Selection`, `Layers`, `Unknown` | `Layers` and `Text` take priority over `Pen1`/`Pen2` since they highlight alongside the prior tool |
| `pen1_brush`, `pen2_brush` | `Ballpoint`, `Fineliner`, `Highlighter`, `Marker`, `Pencil`, `MechanicalPencil`, `Paintbrush`, `Calligraphy`, `Shader`, `Unknown` | Matched via 16×20 (`[u16; 20]`) normalized nib bitmaps (works active & inactive) |
| `pen1_color`, `pen2_color` | `Black`, `Gray`, `White`, `Yellow`, `Red`, `Green`, `Blue`, `Magenta`, `Cyan`, `Other`, `Unknown` | Sampled from the 10×10 interior of each pen's RGB332 color dot |
| `drawer_open` | `bool` | Detects bordered popovers (pen/brush/color, eraser, text, layers) above the bar |
| `zoomed` | `bool` | Top-center zoom pill; shrinks `writable_rect` inside zoomed-out margins |
| `writable_rect` | `(x0, y0, x1, y1)` | Safe canvas region clear of toolbar, close button, and zoom margins |

### Persistence Across Toolbar Collapse

When the user collapses the toolbar (`toolbar_open: true → false`), the icon bar disappears from `/dev/fb0`. Rather than forgetting what tool is active, `UiStateFsm::step()` carries forward the previous `active_tool` (excluding modal `Layers`), `pen1_color`, `pen2_color`, `pen1_brush`, and `pen2_brush`:

* Collapsing while on **`Pen1`** or **`Pen2`** preserves the pen and keeps `can_draw() == true`.
* Collapsing while on **`Eraser`** or **`Selection`** preserves that tool and keeps `can_draw() == false`.

### Safety Invariant (Kani-Proved)

`proof_ui_fsm_safety_and_invalidation` in `device/core/src/kani_proofs.rs` proves over all symbolic inputs:

1. **`can_draw()` is strictly `false`** for `Unknown`, `Stale`, `OffNotebook`, any `drawer_open == true`, any invalid `writable_rect`, or any detect-only tool (`Text`, `Eraser`, `Selection`, `Layers`).
2. **Immediate invalidation:** Any `PhysicalInput` (pen, finger, folio, power) immediately transitions `Verified → Stale` and forces `can_draw() == false`.

### Event-Driven Refresh (Zero Idle Polling)

```mermaid
sequenceDiagram
    participant User as Physical Input (event0..3)
    participant Engine as Daemon Engine
    participant FB as /dev/fb0 (ROI-only)
    participant Host as Host (Bridge)

    Note over Engine,Host: Startup: 1 capture -> MSG_UI_STATE(Verified)
    User->>Engine: Finger / pen down
    Engine-->>Host: MSG_UI_STATE(Stale, can_draw=false)
    User->>Engine: Finger / pen lifted
    Note over Engine: Cooldown (500 ms) + UI settle (250 ms)
    Engine->>FB: 1x observe_rgb332_screen() (ROI-only)
    FB-->>Engine: UiState
    Engine-->>Host: MSG_UI_STATE(Verified, ...)
    Note over Engine: Idle — 0 framebuffer reads until next input
```

---

## 2. Session & Stylus Preemption Machine (`SessionFsm`)

`device/core/src/fsm.rs` manages virtual drawing (`DRAW_STROKES`) and guarantees physical human input always wins:

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Drawing: DRAW_STROKES (allow_write && !physical_present)
    Drawing --> Idle: batch complete / ABORT -> LiftAll
    Idle --> Yielded: physical pen / finger / folio / power
    Drawing --> Yielded: physical input -> atomic LiftAll + ACK(yielded)
    Yielded --> Cooldown: all physical inputs released
    Cooldown --> Yielded: new physical input
    Cooldown --> Idle: 500 ms elapsed -> PEN_STATE(idle)
    Idle --> Shutdown: EOF / signal / watchdog
    Drawing --> Shutdown: EOF / signal / watchdog -> LiftAll
```

* **Atomic preemption:** Physical input during a stroke immediately emits `BTN_TOUCH=0`, `ABS_PRESSURE=0`, lifts the active virtual tool, and replies `ACK(yielded)`.
* **Cooldown recovery:** Returning to `Idle` requires all physical inputs released plus a 500 ms cooldown so multi-stroke human handwriting is never interrupted.
* **Watchdog & teardown:** A 15 s `CLOCK_BOOTTIME` watchdog (reset by host `PING`) guarantees clean pen lift and process exit if SSH stalls or the cable is unplugged.
