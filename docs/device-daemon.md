# Device Daemon

The device binary (`device/daemon`) is a single-threaded, static `aarch64-unknown-linux-musl` Rust executable (`348 KB`) that runs purely from `/tmp` (`tmpfs`) with zero flash writes.

## How It Runs

1. **Ephemeral deploy:** Over a single SSH channel, the host streams the binary into `/tmp/rm-bridge.$$`, verifies its SHA-256, and `exec`s it.
2. **Self-unlink & single instance:** On startup, the daemon unlinks its own `/tmp` file immediately (Linux keeps it in RAM until exit) and binds an abstract Unix socket so duplicate sessions fail cleanly with `already_running`.
3. **Tablet-friendly priority:** Runs at low CPU priority (`nice +10`) and highest OOM score (`oom_score_adj = 1000`) so `xochitl` is never starved or killed first.
4. **Clean teardown:** Attached directly to the SSH pipe — disconnecting, `Ctrl+C`, or unplugging the cable cleanly releases any active virtual pen and exits, leaving zero files behind.

## What It Handles

* **Notebook watching:** Watches `xochitl/` for saved `.rm`, `.metadata`, and `.content` updates, debounces rapid bursts, and pushes them to the host without polling.
* **Physical input & preemption:** Listens to the Paper Pro's stylus, touch, folio cover, and power button. Any physical touch immediately aborts virtual drawing, lifts the virtual pen, and waits through a 500 ms cooldown before allowing virtual drawing again.
* **Virtual stylus (opt-in `--allow-write`):** Injects batched `DRAW_STROKES` directly into `xochitl`'s stylus input with hardware-paced ticks (~240 Hz), hover-prepositioning (no stray connecting lines), and echo filtering so injected events are never mistaken for human input.
* **On-device UI state (`--allow-screen`):** Runs `UiStateFsm` (`0.00%` idle CPU, 1 wakeup/5 s, `13.9 MB` fixed `VmRSS`) with zero idle framebuffer polling. See [State Machines](state-machine.md).

## Sandboxing & Verification

After opening its startup descriptors, the daemon installs a strict `seccomp-bpf` allowlist so it cannot open new files for writing, truncate or delete files, spawn processes, or run privileged system calls. Without `--allow-write`, even stylus input stays strictly read-only.

Core protocol and state-machine invariants (`device/core`, `#![no_std]`, `#![forbid(unsafe_code)]`) are verified with **Kani** formal proofs, **Deterministic Simulation Testing** (seeded fault injection proving zero idle framebuffer polling), and a shared **35-snapshot UI fixture suite** (`fixtures/snapshots/`) validated identically in Rust and Python:

```bash
cargo clippy --manifest-path device/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path device/Cargo.toml
cargo kani --manifest-path device/Cargo.toml -p rm-bridge-core
uv run --project host --extra dev --extra mcp pytest host/tests/test_host.py -v
```

## Crate Layout

```text
device/
├── core/src/         # #![no_std], #![forbid(unsafe_code)], zero-alloc logic
│   ├── protocol.rs   # Framing & wire codec
│   ├── fsm.rs        # Session & physical-pen preemption FSM
│   ├── ui_fsm.rs     # UI state FSM & ROI-only RGB332 screen observer
│   ├── queue.rs      # Bounded priority outbound queue
│   ├── coalesce.rs   # File-event debouncer
│   └── kani_proofs.rs # Formal Kani verification harnesses
└── daemon/src/       # Thin Linux syscall & epoll shell
    ├── main.rs       # Startup, self-unlink, single-instance lock
    ├── engine.rs     # Syscall-independent event loop (tested via DST)
    └── linux.rs      # epoll, inotify, evdev, screen capture, seccomp-bpf
```
