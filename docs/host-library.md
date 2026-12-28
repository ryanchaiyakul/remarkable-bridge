# Host Library

`host/` is a minimal, expressive Python library (`uv` + `paramiko`) with no background server. Import `Bridge` and `Canvas` directly in scripts, notebooks, or AI agents.

## Setup

Create `.env` from `.env.example` (uses the tablet's built-in Developer Mode SSH password — no SSH keys written to flash):

```bash
REMARKABLE_HOST=<tablet-ip>
REMARKABLE_SSH_PASSWORD=<developer-mode-password>
```

Run scripts via `uv`:

```bash
uv run --project host --env-file .env python3 your_script.py
```

## Drawing with `Canvas` & `using_tool("pen2")`

All coordinates use canonical **`810×1080` screen pixels**. Reserve `pen2` for AI or automated output — `using_tool("pen2")` idempotently activates `pen2` (never double-tapping if already active), verifies no drawer is open, and restores your previous pen on exit:

```python
from remarkable_bridge import Bridge, Canvas, find_empty_rect

with Bridge.connect(allow_write=True, allow_screen=True) as rm:
    with rm.using_tool("pen2") as ui:
        c = (
            Canvas()
            .text("Summary", x=0, y=0, font="times", size=34)
            .rect(0, 48, 220, 140)
            .arrow(235, 94, 305, 94)
            .circle(375, 94, 55)
            .svg('<svg viewBox="0 0 100 100"><polygon points="50,5 95,95 5,95"/></svg>', x=460, y=40, width=110)
        )
        rect = find_empty_rect(rm.capture_screen(), writable_rect=ui.writable_rect)
        if rect:
            rm.draw(c.fit(rect))
    # automatically restores pen1 here
```

* **Fast single-stroke text & streaming:** `rm.draw_text(text, x=..., y=..., size=32.0, font=...)` and `rm.text_writer(...).stream(chunks)` render 32 built-in Hershey single-stroke fonts (`"sans"`, `"times"`, `"cursive"`, `"script"`, `"gothic"`, etc.) at ~30+ chars/sec, stopping immediately on `AckStatus.YIELDED` if you touch the screen.
* **Template-safe auto-placement:** `find_empty_rect(frame, writable_rect=ui.writable_rect)` ignores lined and grid template rules automatically.
* **Erasing & recovery:** `rm.erase_rect(x0, y0, x1, y1)`, `rm.undo()`, `rm.redo()`, `rm.tap(x, y)`.

## Live UI State & Events

```python
from remarkable_bridge import Bridge, PenStateEvent, RmFileEvent, UiStateEvent

with Bridge.connect(allow_screen=True) as rm:
    ui = rm.wait_ui_state()
    print(f"tool={ui.active_tool} p1={ui.pen1_brush}/{ui.pen1_color} p2={ui.pen2_brush}/{ui.pen2_color} drawable={ui.can_draw}")

    for ev in rm.events():
        if isinstance(ev, UiStateEvent):
            print("ui:", ev.status, ev.active_tool, ev.can_draw)
        elif isinstance(ev, PenStateEvent):
            print("pen:", ev.state.name)
        elif isinstance(ev, RmFileEvent):
            print("saved:", ev.rel_path, len(ev.data))
```

* **`rm.ui_state` / `rm.wait_ui_state(...)` / `rm.can_draw`:** Backed directly by device-pushed `MSG_UI_STATE` events (zero `/dev/fb0` round-trips when verified).
* **`rm.capture_screen(color=True)`:** On-demand `810×1080` grayscale or RGB332 screenshot (~90 ms).

## MCP Server (`--extra mcp`)

Run with `uv run --project host --extra mcp --env-file .env remarkable-bridge-mcp`. Exposes **6 orthogonal, safety-enforced tools**:

* `get_state` — zero-cost live UI, pen/brush/color, and latest `.rm` path (0 `/dev/fb0` reads).
* `get_screen(color=True, region=None)` — true RGB PNG (or cropped region) + `suggested_empty_rect`.
* `write_text(..., pen="pen2", restore_pen=True)` — auto-placed, bounds-checked, atomic `pen2 → pen1`.
* `draw_svg(..., pen="pen2", restore_pen=True)` — auto-placed SVG diagrams/sketches, atomic `pen2 → pen1`.
* `erase_region(x0, y0, x1, y1)` — hardware rubber sweep clamped to `writable_rect`.
* `undo_redo(action, count=1)` — guarded undo/redo.
