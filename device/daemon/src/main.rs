//! Entry point for `rm-bridge-daemon` (reMarkable Paper Pro `aarch64-musl`).

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    use rm_bridge_core::fsm::FsmConfig;
    use rm_bridge_core::protocol::{MAX_FRAME_SIZE, MAX_POINTS, MAX_STROKES};
    use rm_bridge_daemon::engine::{DeviceIo, Engine, DEFAULT_DEBOUNCE_US};

    let mut args = std::env::args_os();
    let _argv0 = args.next();
    let mut self_path: Option<std::ffi::OsString> = None;
    let mut allow_write = false;
    let mut allow_screen = false;

    for arg in args {
        if arg == "--allow-write" {
            allow_write = true;
        } else if arg == "--allow-screen" {
            allow_screen = true;
        } else if self_path.is_none() {
            self_path = Some(arg);
        }
    }

    // 1. Self-unlink immediately so /tmp stays clean even on SIGKILL.
    if let Some(ref path) = self_path {
        linux::self_unlink(path);
    }

    // 2. Enforce single-instance abstract Unix socket (\0rm-bridge).
    let instance_sock = match linux::bind_single_instance() {
        Ok(sock) => sock,
        Err(e) if e == libc::EADDRINUSE => linux::emit_already_running_and_exit(),
        Err(_) => std::process::exit(1),
    };

    // 3. Lower scheduling priority, raise oom_score_adj, ignore SIGPIPE.
    linux::configure_process_safety();

    // 4 & 5. Open descriptors, locate screen mem (if --allow-screen), install seccomp-bpf.
    let (mut io, initial_pen) =
        match linux::LinuxIo::init(allow_write, allow_screen, instance_sock) {
            Ok(v) => v,
            Err(_) => std::process::exit(1),
        };

    // 6. Allocate fixed-capacity engine buffers once on the heap and run epoll loop.
    let start_us = io.now_us();
    let mut cfg = FsmConfig::new(allow_write);
    cfg.allow_screen = allow_screen;
    let mut engine = Box::new(
        Engine::<MAX_STROKES, MAX_POINTS, 4096, 64, 2_097_152, 16, 64, 128>::new(
            cfg,
            initial_pen,
            start_us,
            MAX_FRAME_SIZE,
            DEFAULT_DEBOUNCE_US,
        ),
    );
    engine.enqueue_handshake();

    while engine.step(&mut io) {}
}

#[cfg(not(target_os = "linux"))]
fn main() {
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        b"rm-bridge-daemon targets Linux (aarch64-unknown-linux-musl).\n",
    );
    std::process::exit(2);
}
