# remarkable-bridge

A fast, RAM-only bridge between a **reMarkable Paper Pro** and your computer over a single SSH connection.

## What You Can Do

* **Write & draw natively on notebooks:** Render fast single-stroke Hershey typography (32 built-in fonts at ~30+ chars/sec), ASCII box diagrams, geometric primitives, and arbitrary SVGs straight through `xochitl`'s native ink pipeline — saved automatically and undoable with two-finger tap.
* **Stream live AI completions safely:** Stream text token-by-token onto the page; the instant your pen, finger, or folio touches the tablet, drawing yields with zero stray lines.
* **Track live tablet UI state:** Automatically knows whether you're on a notebook, toolbar position (`right` / `bottom` / collapsed), active tool (`pen1`, `pen2`, `text`, `eraser`, `selection`, `layers`), all 9 brush types, pen colors, zoom state, and open drawers — pushed event-driven with `0.00%` idle CPU.
* **Capture screens & notebook edits:** Grab `810×1080` grayscale or RGB332 screenshots (~90 ms) and receive debounced `.rm` updates as you write.
* **Plug into AI agents (MCP):** Optional `remarkable-bridge-mcp` server layered directly on `Bridge`.

## How It Fits Together

```text
reMarkable Paper Pro (/tmp/rm-bridge.$$)   1x SSH ($REMARKABLE_HOST)      Host (Python / uv + paramiko)
Static Rust aarch64-musl (RAM-only)       ◄── framed stdio pipe ──►
  • Single-threaded epoll loop                                            • Bridge library (programmatic API)
  • inotify (xochitl/ + <uuid>/*.rm)      ──── RM_FILE (coalesced) ───►     - ephemeral deploy & teardown
  • evdev (/dev/input/event0..3)          ──── PEN_STATE (edges) ─────►     - live tool/brush/color/drawer sync
  • UiStateFsm (post-touch, zero poll)    ──── UI_STATE (16B) ────────►     - single-stroke text, ASCII, SVG
  • evdev stylus injection (opt-in)       ◄─── DRAW_STROKES / ABORT /         & streaming AI completions
                                               CAPTURE_SCREEN / PING      • Optional MCP server
```

Runs purely from `/tmp` (`348 KB` static binary, `13.9 MB` fixed RAM, seccomp-jailed), never writes to tablet flash, and cleans up automatically on disconnect.

## Documentation

* **[Host Library](host-library.md)** — Quickstart, Python `Bridge` API, drawing examples, live events, and MCP server.
* **[Device Daemon](device-daemon.md)** — How the RAM-only tablet daemon works, sandboxing, performance, and test commands.
* **[State Machines](state-machine.md)** — Visual guide to `UiStateFsm` (UI tracking & safety invariants) and `SessionFsm` (stylus preemption).
