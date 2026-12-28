//! Linux `aarch64-unknown-linux-musl` I/O shell for `rm-bridge-daemon`.
//!
//! Implements [`DeviceIo`] over `epoll`, `signalfd`, `timerfd`, `inotify`,
//! `/dev/input/event*` (read + opt-in stylus injection), `/proc/<pid>/mem`
//! framebuffer reads, and a post-startup `seccomp-bpf` allowlist.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rm_bridge_core::fsm::{PhysicalPen, UinputAction};
use rm_bridge_core::protocol::{
    encode_device_message, DeviceErrorCode, DeviceMessage, DrawTool, MAGIC, MAX_FRAME_SIZE,
    SCREEN_FMT_RGB332_RLE,
};
use rm_bridge_daemon::engine::{DeviceIo, IoError, PollMask, WatchEvent};

const XOCHITL_DIR: &str = "/home/root/.local/share/remarkable/xochitl";
const EVENT0_PATH: &str = "/dev/input/event0"; // snvs-powerkey
const EVENT1_PATH: &str = "/dev/input/event1"; // Hall effect sensors (folio SW_LID)
const EVENT2_PATH: &str = "/dev/input/event2"; // Elan marker input (stylus + eraser)
const EVENT3_PATH: &str = "/dev/input/event3"; // Elan touch input (fingers/palm/pan/zoom)

// Linux evdev constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_SW: u16 = 0x05;
const SYN_REPORT: u16 = 0x00;
const SYN_DROPPED: u16 = 0x03;

const SW_LID: u16 = 0x00;
const KEY_POWER: u16 = 0x074;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOOL_RUBBER: u16 = 0x141;
const BTN_TOUCH: u16 = 0x14a;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_DISTANCE: u16 = 0x19;
const ABS_TILT_X: u16 = 0x1a;
const ABS_TILT_Y: u16 = 0x1b;

/// Real Paper Pro stylus emits `ABS_DISTANCE` in ~1000..18300 (even while touching),
/// whereas our virtual stylus only emits `0` or `20`. Any `ABS_DISTANCE > 100` is
/// unmistakably the physical pen (even when kernel deduplicates `BTN_TOOL_PEN=1`).
const PHYSICAL_ABS_DISTANCE_THRESHOLD: i32 = 100;

// Linux ioctl request numbers (aarch64; typed as libc::Ioctl for musl/glibc portability)
const EVIOCGKEY_96: libc::Ioctl = 0x8060_4518_u32 as libc::Ioctl; // _IOC(_IOC_READ, 'E', 0x18, 96)
const EVIOCGSW_8: libc::Ioctl = 0x8008_451b_u32 as libc::Ioctl; // _IOC(_IOC_READ, 'E', 0x1b, 8)

/// Token values stored in `epoll_event.u64`.
const TOK_STDIN: u64 = 1;
const TOK_STDOUT: u64 = 2;
const TOK_SIGNAL: u64 = 3;
const TOK_TIMER: u64 = 4;
const TOK_INOTIFY: u64 = 5;
const TOK_EVDEV: u64 = 6;
const TOK_POWER: u64 = 7;
const TOK_FOLIO: u64 = 8;
const TOK_TOUCH: u64 = 9;

pub struct LinuxIo {
    epoll_fd: OwnedFd,
    signal_fd: OwnedFd,
    timer_fd: OwnedFd,
    inotify_fd: OwnedFd,
    evdev_fd: OwnedFd,
    power_fd: Option<OwnedFd>,
    folio_fd: Option<OwnedFd>,
    touch_fd: Option<OwnedFd>,
    screen_mem_fd: Option<OwnedFd>,
    screen_fb_addr: u64,
    screen_strip_buf: Box<[u8]>,
    allow_write: bool,
    /// Tracks our own injected key states so we only expect kernel echoes on actual transitions.
    injected_tool_pen: bool,
    injected_tool_rubber: bool,
    injected_touch: bool,
    expected_key_echoes: VecDeque<(u16, i32)>,
    _instance_sock: OwnedFd,
    stdout_armed: bool,
    pen: PhysicalPen,
    last_evdev_activity_us: u64,
    resync_due: bool,
    watches: HashMap<i32, PathBuf>,
    root_wd: i32,
    pending_watches: VecDeque<WatchEvent>,
    inotify_buf: Box<[u8; 8192]>,
    last_deadline_us: Option<u64>,
}

/// Unlinks the uploaded binary path (`argv[1]`) so `/tmp` has zero files even on `SIGKILL`.
pub fn self_unlink(path: &OsStr) {
    if let Ok(cpath) = CString::new(path.as_bytes()) {
        // SAFETY: `cpath` is a valid NUL-terminated string.
        unsafe {
            libc::unlink(cpath.as_ptr());
        }
    }
}

/// Binds abstract Unix socket `\0rm-bridge` to enforce single-instance execution.
pub fn bind_single_instance() -> Result<OwnedFd, i32> {
    // SAFETY: Standard Linux socket/bind on abstract namespace.
    unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        );
        if fd < 0 {
            return Err(errno());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let name = b"\0rm-bridge";
        for (dst, &src) in addr.sun_path.iter_mut().zip(name.iter()) {
            *dst = src as libc::c_char;
        }
        let addr_len = (std::mem::size_of::<libc::sa_family_t>() + name.len()) as libc::socklen_t;
        let rc = libc::bind(
            owned.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            addr_len,
        );
        if rc < 0 {
            return Err(errno());
        }
        Ok(owned)
    }
}

/// Emits `b"RMB1" + DEVICE_ERROR(AlreadyRunning)` on stdout when a second instance starts.
pub fn emit_already_running_and_exit() -> ! {
    let mut buf = [0u8; 32];
    if let Some(m) = buf.get_mut(..MAGIC.len()) {
        m.copy_from_slice(&MAGIC);
    }
    let rest = buf.get_mut(MAGIC.len()..).unwrap_or(&mut []);
    if let Ok(n) = encode_device_message(
        &DeviceMessage::DeviceError(DeviceErrorCode::AlreadyRunning),
        rest,
    ) {
        let total = MAGIC.len().saturating_add(n);
        if let Some(slice) = buf.get(..total) {
            let _ = std::io::stdout().write_all(slice);
            let _ = std::io::stdout().flush();
        }
    }
    std::process::exit(0);
}

/// Lowers scheduling priority, raises OOM score so `xochitl` is never killed first,
/// and ignores `SIGPIPE`.
pub fn configure_process_safety() {
    let _ = fs::write("/proc/self/oom_score_adj", b"1000\n");
    // SAFETY: Standard POSIX process priority and signal disposition calls.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

impl LinuxIo {
    pub fn init(
        allow_write: bool,
        allow_screen: bool,
        instance_sock: OwnedFd,
    ) -> Result<(Self, PhysicalPen), i32> {
        set_nonblocking(libc::STDIN_FILENO)?;
        set_nonblocking(libc::STDOUT_FILENO)?;
        let _ = set_nonblocking(libc::STDERR_FILENO);

        let epoll_fd = create_epoll()?;
        let signal_fd = create_signalfd()?;
        let timer_fd = create_timerfd()?;
        let inotify_fd = create_inotify()?;
        let evdev_fd = open_evdev(EVENT2_PATH, allow_write)?;
        let power_fd = open_evdev(EVENT0_PATH, false).ok();
        let folio_fd = open_evdev(EVENT1_PATH, false).ok();
        let touch_fd = open_evdev(EVENT3_PATH, false).ok();
        let (screen_mem_fd, screen_fb_addr) = if allow_screen {
            match open_xochitl_screen_mem() {
                Some((fd, addr)) => (Some(fd), addr),
                None => (None, 0),
            }
        } else {
            (None, 0)
        };

        let mut initial_pen = query_evdev_keys(evdev_fd.as_raw_fd());
        if let Some(ref ffd) = folio_fd {
            initial_pen.folio_closed = query_sw_lid(ffd.as_raw_fd());
        }

        epoll_add(epoll_fd.as_raw_fd(), libc::STDIN_FILENO, libc::EPOLLIN, TOK_STDIN)?;
        epoll_add(epoll_fd.as_raw_fd(), signal_fd.as_raw_fd(), libc::EPOLLIN, TOK_SIGNAL)?;
        epoll_add(epoll_fd.as_raw_fd(), timer_fd.as_raw_fd(), libc::EPOLLIN, TOK_TIMER)?;
        epoll_add(epoll_fd.as_raw_fd(), inotify_fd.as_raw_fd(), libc::EPOLLIN, TOK_INOTIFY)?;
        epoll_add(epoll_fd.as_raw_fd(), evdev_fd.as_raw_fd(), libc::EPOLLIN, TOK_EVDEV)?;
        if let Some(ref fd) = power_fd {
            let _ = epoll_add(epoll_fd.as_raw_fd(), fd.as_raw_fd(), libc::EPOLLIN, TOK_POWER);
        }
        if let Some(ref fd) = folio_fd {
            let _ = epoll_add(epoll_fd.as_raw_fd(), fd.as_raw_fd(), libc::EPOLLIN, TOK_FOLIO);
        }
        if let Some(ref fd) = touch_fd {
            let _ = epoll_add(epoll_fd.as_raw_fd(), fd.as_raw_fd(), libc::EPOLLIN, TOK_TOUCH);
        }

        let mut io = Self {
            epoll_fd,
            signal_fd,
            timer_fd,
            inotify_fd,
            evdev_fd,
            power_fd,
            folio_fd,
            touch_fd,
            screen_mem_fd,
            screen_fb_addr,
            screen_strip_buf: if allow_screen {
                vec![0u8; 1632 * 4 * 2].into_boxed_slice()
            } else {
                Vec::new().into_boxed_slice()
            },
            allow_write,
            injected_tool_pen: false,
            injected_tool_rubber: false,
            injected_touch: false,
            expected_key_echoes: VecDeque::with_capacity(64),
            _instance_sock: instance_sock,
            stdout_armed: false,
            pen: initial_pen,
            last_evdev_activity_us: 0,
            resync_due: false,
            watches: HashMap::with_capacity(64),
            root_wd: -1,
            pending_watches: VecDeque::with_capacity(64),
            inotify_buf: Box::new([0u8; 8192]),
            last_deadline_us: None,
        };
        io.init_xochitl_watches();

        // Install default-kill seccomp-bpf allowlist AFTER all startup setup completes.
        install_seccomp_sandbox(
            io.evdev_fd.as_raw_fd(),
            io.power_fd.as_ref().map(AsRawFd::as_raw_fd),
            io.folio_fd.as_ref().map(AsRawFd::as_raw_fd),
            io.touch_fd.as_ref().map(AsRawFd::as_raw_fd),
        )?;

        Ok((io, initial_pen))
    }

    fn init_xochitl_watches(&mut self) {
        let root = Path::new(XOCHITL_DIR);
        if let Ok(wd) = add_inotify_watch(
            self.inotify_fd.as_raw_fd(),
            root,
            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
        ) {
            self.root_wd = wd;
            self.watches.insert(wd, PathBuf::new());
        }
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let rel = PathBuf::from(entry.file_name());
                    self.watch_subdir(&rel, false);
                }
            }
        }
    }

    fn watch_subdir(&mut self, rel: &Path, scan_existing: bool) {
        let full = Path::new(XOCHITL_DIR).join(rel);
        if let Ok(wd) = add_inotify_watch(
            self.inotify_fd.as_raw_fd(),
            &full,
            libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO,
        ) {
            self.watches.insert(wd, rel.to_path_buf());
            if scan_existing {
                if let Ok(entries) = fs::read_dir(&full) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if is_watched_ext(name.as_bytes()) {
                            let mut rel_file = rel.to_path_buf();
                            rel_file.push(&name);
                            self.pending_watches.push_back(WatchEvent::Modified(
                                rel_file.as_os_str().as_bytes().to_vec(),
                            ));
                        }
                    }
                }
            }
        }
    }

    fn set_stdout_epoll(&mut self, want_write: bool) -> Result<(), IoError> {
        if want_write == self.stdout_armed {
            return Ok(());
        }
        let res = if want_write {
            epoll_add(
                self.epoll_fd.as_raw_fd(),
                libc::STDOUT_FILENO,
                libc::EPOLLOUT,
                TOK_STDOUT,
            )
        } else {
            epoll_del(self.epoll_fd.as_raw_fd(), libc::STDOUT_FILENO)
        };
        if res.is_ok() {
            self.stdout_armed = want_write;
            Ok(())
        } else {
            Err(IoError::Other)
        }
    }

    fn arm_timer(&mut self, deadline_us: Option<u64>) {
        if deadline_us == self.last_deadline_us {
            return;
        }
        self.last_deadline_us = deadline_us;
        let its = match deadline_us {
            Some(us) => libc::itimerspec {
                it_interval: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
                it_value: libc::timespec {
                    tv_sec: (us / 1_000_000) as i64,
                    tv_nsec: ((us % 1_000_000) * 1_000) as libc::c_long,
                },
            },
            None => libc::itimerspec {
                it_interval: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
                it_value: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
            },
        };
        // SAFETY: Valid timerfd with TFD_TIMER_ABSTIME on CLOCK_BOOTTIME.
        unsafe {
            libc::timerfd_settime(
                self.timer_fd.as_raw_fd(),
                libc::TFD_TIMER_ABSTIME,
                &raw const its,
                std::ptr::null_mut(),
            );
        }
    }
}

impl DeviceIo for LinuxIo {
    fn now_us(&self) -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: Valid timespec pointer for CLOCK_BOOTTIME.
        unsafe {
            libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut ts);
        }
        let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
        let nsec = u64::try_from(ts.tv_nsec).unwrap_or(0);
        secs.saturating_mul(1_000_000)
            .saturating_add(nsec / 1_000)
    }

    fn poll(
        &mut self,
        want_stdout_write: bool,
        next_deadline_us: Option<u64>,
    ) -> Result<PollMask, IoError> {
        self.set_stdout_epoll(want_stdout_write)?;
        self.arm_timer(next_deadline_us);

        // When any physical input is marked active, cap epoll_wait to 100 ms so a
        // deduplicated BTN_TOOL_PEN=0 after LiftAll self-heals via EVIOCGKEY resync.
        let timeout_ms: libc::c_int = if self.pen.is_present() { 100 } else { -1 };

        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
        // SAFETY: Valid epoll fd and event array.
        let n = unsafe {
            libc::epoll_wait(
                self.epoll_fd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                timeout_ms,
            )
        };
        if n < 0 {
            return Err(map_errno(errno()));
        }

        let mut mask = PollMask::default();
        if n == 0 && self.pen.is_present() {
            let now = self.now_us();
            if now.saturating_sub(self.last_evdev_activity_us) >= 100_000 {
                self.resync_due = true;
                mask.evdev_readable = true;
            }
        }
        if !self.pending_watches.is_empty() {
            mask.inotify_readable = true;
        }
        for ev in events.iter().take(usize::try_from(n).unwrap_or(0)) {
            match ev.u64 {
                TOK_STDIN => mask.stdin_readable = true,
                TOK_STDOUT => mask.stdout_writable = true,
                TOK_SIGNAL => mask.signal_fired = true,
                TOK_TIMER => {
                    let mut expirations = 0u64;
                    // SAFETY: Drain 8-byte timerfd counter.
                    unsafe {
                        libc::read(
                            self.timer_fd.as_raw_fd(),
                            (&raw mut expirations).cast::<libc::c_void>(),
                            8,
                        );
                    }
                    mask.timer_fired = true;
                }
                TOK_INOTIFY => mask.inotify_readable = true,
                TOK_EVDEV | TOK_POWER | TOK_FOLIO | TOK_TOUCH => mask.evdev_readable = true,
                _ => {}
            }
        }
        Ok(mask)
    }

    fn read_stdin(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        read_fd(libc::STDIN_FILENO, buf)
    }

    fn write_stdout(&mut self, buf: &[u8]) -> Result<usize, IoError> {
        // SAFETY: Valid non-blocking stdout fd and slice pointer.
        let n = unsafe {
            libc::write(
                libc::STDOUT_FILENO,
                buf.as_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(map_errno(errno()))
        } else {
            Ok(usize::try_from(n).unwrap_or(0))
        }
    }

    fn read_signal(&mut self) -> Result<bool, IoError> {
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::signalfd_siginfo>();
        // SAFETY: Valid signalfd and properly sized buffer.
        let n = unsafe {
            libc::read(
                self.signal_fd.as_raw_fd(),
                (&raw mut info).cast::<libc::c_void>(),
                sz,
            )
        };
        Ok(n > 0)
    }

    fn read_evdev(&mut self) -> Result<Option<PhysicalPen>, IoError> {
        let mut changed = false;

        // 0. If 100 ms elapsed without input events while pen/touch was marked active,
        //    resync directly from kernel EVIOCGKEY/EVIOCGSW bitmaps (source of truth).
        if self.resync_due {
            self.resync_due = false;
            let mut synced = if self.is_injecting() {
                self.pen
            } else {
                query_evdev_keys(self.evdev_fd.as_raw_fd())
            };
            if let Some(ref tfd) = self.touch_fd {
                synced.finger_touch = query_key_bit(tfd.as_raw_fd(), BTN_TOUCH);
            }
            if let Some(ref ffd) = self.folio_fd {
                synced.folio_closed = query_sw_lid(ffd.as_raw_fd());
            }
            if let Some(ref pfd) = self.power_fd {
                synced.power_pressed = query_key_bit(pfd.as_raw_fd(), KEY_POWER);
            }
            if synced != self.pen {
                self.pen = synced;
                return Ok(Some(self.pen));
            }
        }

        // 1. Drain auxiliary devices first (touchscreen, folio lid, power button).
        if let Some(ref tfd) = self.touch_fd {
            changed |= drain_touch_fd(tfd.as_raw_fd(), &mut self.pen);
        }
        if let Some(ref ffd) = self.folio_fd {
            changed |= drain_folio_fd(ffd.as_raw_fd(), &mut self.pen);
        }
        if let Some(ref pfd) = self.power_fd {
            changed |= drain_power_fd(pfd.as_raw_fd(), &mut self.pen);
        }
        if changed {
            self.last_evdev_activity_us = self.now_us();
        }

        // 2. Drain stylus (/dev/input/event2) with echo filtering + ABS_DISTANCE detection.
        let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::input_event>();
        loop {
            // SAFETY: Valid non-blocking evdev fd and `input_event` buffer.
            let n = unsafe {
                libc::read(
                    self.evdev_fd.as_raw_fd(),
                    (&raw mut ev).cast::<libc::c_void>(),
                    sz,
                )
            };
            if n < 0 {
                let err = map_errno(errno());
                if changed {
                    return Ok(Some(self.pen));
                }
                return Err(err);
            }
            if usize::try_from(n).unwrap_or(0) < sz {
                break;
            }
            if ev.type_ == EV_SYN && ev.code == SYN_DROPPED {
                self.expected_key_echoes.clear();
                // Do not misread our own injected BTN_TOOL_PEN/BTN_TOUCH as physical pen.
                if !self.is_injecting() {
                    let resynced = query_evdev_keys(self.evdev_fd.as_raw_fd());
                    self.pen.tool_pen = resynced.tool_pen;
                    self.pen.tool_rubber = resynced.tool_rubber;
                    self.pen.touch = resynced.touch;
                    return Ok(Some(self.pen));
                }
                continue;
            }
            if ev.type_ == EV_SYN && ev.code == SYN_REPORT {
                if changed {
                    return Ok(Some(self.pen));
                }
            } else if ev.type_ == EV_ABS
                && ev.code == ABS_DISTANCE
                && ev.value > PHYSICAL_ABS_DISTANCE_THRESHOLD
            {
                self.last_evdev_activity_us = self.now_us();
                // Unmistakable physical stylus signature even if kernel deduplicated BTN_TOOL_PEN=1.
                if !self.pen.tool_pen {
                    self.pen.tool_pen = true;
                    changed = true;
                }
            } else if ev.type_ == EV_KEY {
                if self.expected_key_echoes.front() == Some(&(ev.code, ev.value)) {
                    self.expected_key_echoes.pop_front();
                    continue;
                }
                self.last_evdev_activity_us = self.now_us();
                let pressed = ev.value != 0;
                match ev.code {
                    BTN_TOOL_PEN => {
                        self.pen.tool_pen = pressed;
                        changed = true;
                    }
                    BTN_TOOL_RUBBER => {
                        self.pen.tool_rubber = pressed;
                        changed = true;
                    }
                    BTN_TOUCH => {
                        self.pen.touch = pressed;
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        Ok(changed.then_some(self.pen))
    }

    fn read_inotify(&mut self) -> Result<Option<WatchEvent>, IoError> {
        if let Some(ev) = self.pending_watches.pop_front() {
            return Ok(Some(ev));
        }
        let n = read_fd(self.inotify_fd.as_raw_fd(), self.inotify_buf.as_mut_slice())?;
        let mut offset = 0usize;
        let hdr_sz = std::mem::size_of::<libc::inotify_event>();

        while offset.saturating_add(hdr_sz) <= n {
            let Some(hdr_slice) = self.inotify_buf.get(offset..offset + hdr_sz) else {
                break;
            };
            // SAFETY: Reading unaligned POD `inotify_event` header from byte buffer.
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(hdr_slice.as_ptr().cast()) };
            let name_len = usize::try_from(ev.len).unwrap_or(0);
            let next_offset = offset.saturating_add(hdr_sz).saturating_add(name_len);

            if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                self.pending_watches.push_back(WatchEvent::Overflow);
                self.init_xochitl_watches();
            } else if (ev.mask & libc::IN_IGNORED) != 0 {
                self.watches.remove(&ev.wd);
            } else if name_len > 0 {
                if let Some(raw_name) = self.inotify_buf.get(offset + hdr_sz..next_offset) {
                    let trimmed = raw_name
                        .iter()
                        .position(|&b| b == 0)
                        .and_then(|end| raw_name.get(..end))
                        .unwrap_or(raw_name);
                    if (ev.mask & libc::IN_ISDIR) != 0 && ev.wd == self.root_wd {
                        let rel = PathBuf::from(OsStr::from_bytes(trimmed));
                        self.watch_subdir(&rel, true);
                    } else if is_watched_ext(trimmed) {
                        if let Some(dir) = self.watches.get(&ev.wd) {
                            let mut rel = dir.clone();
                            rel.push(OsStr::from_bytes(trimmed));
                            self.pending_watches.push_back(WatchEvent::Modified(
                                rel.as_os_str().as_bytes().to_vec(),
                            ));
                        }
                    }
                }
            }
            offset = next_offset;
        }
        Ok(self.pending_watches.pop_front())
    }

    fn read_rm_file(&mut self, rel_path: &[u8], out: &mut [u8]) -> Result<usize, IoError> {
        let full = Path::new(XOCHITL_DIR).join(OsStr::from_bytes(rel_path));
        let cpath = CString::new(full.as_os_str().as_bytes()).map_err(|_| IoError::Other)?;
        // SAFETY: Strictly O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC (allowed by seccomp).
        let fd = unsafe {
            libc::openat(
                libc::AT_FDCWD,
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(IoError::Other);
        }
        // SAFETY: `fd` is a valid newly opened descriptor.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|_| IoError::Other)?;
        if !meta.is_file() {
            return Err(IoError::Other);
        }
        let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if size > MAX_FRAME_SIZE || size > out.len() {
            return Err(IoError::FileTooLarge);
        }
        let dst = out.get_mut(..size).ok_or(IoError::FileTooLarge)?;
        file.read_exact(dst).map_err(|_| IoError::Other)?;
        Ok(size)
    }

    fn apply_uinput(&mut self, action: UinputAction) -> Result<(), IoError> {
        if !self.allow_write {
            return Ok(());
        }
        let fd = self.evdev_fd.as_raw_fd();
        let events: &[libc::input_event] = match action {
            UinputAction::EmitPoint {
                tool,
                x,
                y,
                pressure,
                tilt_x,
                tilt_y,
            } => {
                let tool_code = match tool {
                    DrawTool::Pen => BTN_TOOL_PEN,
                    DrawTool::Rubber => BTN_TOOL_RUBBER,
                };
                // Hover-preposition at (x, y) before touchdown so xochitl never
                // starts the stroke at the previous stroke's end coordinate.
                if !self.injected_touch {
                    let hover = [
                        make_ev(EV_KEY, tool_code, 1),
                        make_ev(EV_ABS, ABS_DISTANCE, 20),
                        make_ev(EV_ABS, ABS_X, i32::from(x)),
                        make_ev(EV_ABS, ABS_Y, i32::from(y)),
                        make_ev(EV_SYN, SYN_REPORT, 0),
                    ];
                    let _ = self.inject_events(fd, &hover);
                }
                let batch = [
                    make_ev(EV_KEY, tool_code, 1),
                    make_ev(EV_KEY, BTN_TOUCH, 1),
                    make_ev(EV_ABS, ABS_DISTANCE, 0),
                    make_ev(EV_ABS, ABS_X, i32::from(x)),
                    make_ev(EV_ABS, ABS_Y, i32::from(y)),
                    make_ev(EV_ABS, ABS_PRESSURE, i32::from(pressure)),
                    make_ev(EV_ABS, ABS_TILT_X, i32::from(tilt_x)),
                    make_ev(EV_ABS, ABS_TILT_Y, i32::from(tilt_y)),
                    make_ev(EV_SYN, SYN_REPORT, 0),
                ];
                return self.inject_events(fd, &batch);
            }
            UinputAction::LiftTouch => &[
                make_ev(EV_KEY, BTN_TOUCH, 0),
                make_ev(EV_ABS, ABS_PRESSURE, 0),
                make_ev(EV_ABS, ABS_DISTANCE, 20),
                make_ev(EV_SYN, SYN_REPORT, 0),
            ],
            UinputAction::LiftAll { tool } => {
                let tool_code = match tool {
                    DrawTool::Pen => BTN_TOOL_PEN,
                    DrawTool::Rubber => BTN_TOOL_RUBBER,
                };
                let batch = [
                    make_ev(EV_KEY, BTN_TOUCH, 0),
                    make_ev(EV_ABS, ABS_PRESSURE, 0),
                    make_ev(EV_KEY, tool_code, 0),
                    make_ev(EV_SYN, SYN_REPORT, 0),
                ];
                return self.inject_events(fd, &batch);
            }
        };
        self.inject_events(fd, events)
    }

    fn destroy_uinput(&mut self) {}

    fn capture_screen(&mut self, format: u8, out: &mut [u8]) -> Result<(u16, u16, usize), IoError> {
        const SRC_W: usize = 1620;
        const SRC_STRIDE: usize = 1632;
        const SRC_H: usize = 2160;
        const DST_W: usize = SRC_W / 2; // 810
        const DST_H: usize = SRC_H / 2; // 1080
        const ROW_BYTES: usize = SRC_STRIDE * 4;
        const TWO_ROW_BYTES: usize = ROW_BYTES * 2;
        const OUT_LEN: usize = DST_W * DST_H;

        let Some(ref mem_fd) = self.screen_mem_fd else {
            return Err(IoError::Other);
        };
        if out.len() < OUT_LEN || self.screen_strip_buf.len() < TWO_ROW_BYTES {
            return Err(IoError::FileTooLarge);
        }

        let fd = mem_fd.as_raw_fd();
        let is_rgb332 = format == SCREEN_FMT_RGB332_RLE;

        for dst_y in 0..DST_H {
            let offset = self
                .screen_fb_addr
                .saturating_add((dst_y.saturating_mul(TWO_ROW_BYTES)) as u64);
            // SAFETY: Read-only pread64 into pre-allocated `screen_strip_buf` (allowed by seccomp).
            let n = unsafe {
                libc::pread(
                    fd,
                    self.screen_strip_buf.as_mut_ptr().cast::<libc::c_void>(),
                    TWO_ROW_BYTES,
                    offset as i64,
                )
            };
            if n != TWO_ROW_BYTES as isize {
                return Err(IoError::Other);
            }

            let strip = &self.screen_strip_buf;

            let out_row_start = dst_y.saturating_mul(DST_W);
            for dst_x in 0..DST_W {
                let sx = dst_x.saturating_mul(2);
                let p0 = sx.saturating_mul(4);
                let p1 = p0.saturating_add(4);
                let p2 = ROW_BYTES.saturating_add(p0);
                let p3 = p2.saturating_add(4);
                let b_avg = (u16::from(strip.get(p0).copied().unwrap_or(255))
                    + u16::from(strip.get(p1).copied().unwrap_or(255))
                    + u16::from(strip.get(p2).copied().unwrap_or(255))
                    + u16::from(strip.get(p3).copied().unwrap_or(255)))
                    >> 2;
                let g_avg = (u16::from(strip.get(p0 + 1).copied().unwrap_or(255))
                    + u16::from(strip.get(p1 + 1).copied().unwrap_or(255))
                    + u16::from(strip.get(p2 + 1).copied().unwrap_or(255))
                    + u16::from(strip.get(p3 + 1).copied().unwrap_or(255)))
                    >> 2;
                let r_avg = (u16::from(strip.get(p0 + 2).copied().unwrap_or(255))
                    + u16::from(strip.get(p1 + 2).copied().unwrap_or(255))
                    + u16::from(strip.get(p2 + 2).copied().unwrap_or(255))
                    + u16::from(strip.get(p3 + 2).copied().unwrap_or(255)))
                    >> 2;

                let encoded = if is_rgb332 {
                    ((r_avg as u8) & 0xE0)
                        | (((g_avg as u8) & 0xE0) >> 3)
                        | ((b_avg as u8) >> 6)
                } else {
                    ((b_avg + g_avg * 2 + r_avg) >> 2) as u8
                };
                if let Some(slot) = out.get_mut(out_row_start.saturating_add(dst_x)) {
                    *slot = encoded;
                }
            }
        }
        Ok((DST_W as u16, DST_H as u16, OUT_LEN))
    }
}

impl LinuxIo {
    const fn is_injecting(&self) -> bool {
        self.injected_tool_pen || self.injected_tool_rubber || self.injected_touch
    }

    fn inject_events(&mut self, fd: RawFd, events: &[libc::input_event]) -> Result<(), IoError> {
        for ev in events {
            if ev.type_ == EV_KEY {
                let pressed = ev.value != 0;
                let state = match ev.code {
                    BTN_TOOL_PEN => Some(&mut self.injected_tool_pen),
                    BTN_TOOL_RUBBER => Some(&mut self.injected_tool_rubber),
                    BTN_TOUCH => Some(&mut self.injected_touch),
                    _ => None,
                };
                if let Some(cur) = state {
                    if *cur != pressed {
                        *cur = pressed;
                        if self.expected_key_echoes.len() >= 128 {
                            self.expected_key_echoes.pop_front();
                        }
                        self.expected_key_echoes.push_back((ev.code, ev.value));
                    }
                }
            }
        }
        write_input_events(fd, events)
    }
}

fn is_watched_ext(name: &[u8]) -> bool {
    name.ends_with(b".rm") || name.ends_with(b".metadata") || name.ends_with(b".content")
}

fn make_ev(type_: u16, code: u16, value: i32) -> libc::input_event {
    libc::input_event {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_,
        code,
        value,
    }
}

fn write_input_events(fd: RawFd, events: &[libc::input_event]) -> Result<(), IoError> {
    let byte_len = std::mem::size_of_val(events);
    // SAFETY: `events` is a contiguous slice of POD `input_event` structs.
    let rc = unsafe { libc::write(fd, events.as_ptr().cast::<libc::c_void>(), byte_len) };
    if rc < 0 {
        Err(map_errno(errno()))
    } else {
        Ok(())
    }
}

fn query_evdev_keys(evdev_fd: RawFd) -> PhysicalPen {
    let mut key_bits = [0u8; 96];
    // SAFETY: EVIOCGKEY(96) writes at most 96 bytes into `key_bits`.
    let rc = unsafe { libc::ioctl(evdev_fd, EVIOCGKEY_96, key_bits.as_mut_ptr()) };
    if rc < 0 {
        return PhysicalPen::default();
    }
    let test_bit = |code: u16| -> bool {
        let idx = usize::from(code / 8);
        let mask = 1u8 << (code % 8);
        key_bits.get(idx).is_some_and(|&b| (b & mask) != 0)
    };
    PhysicalPen {
        tool_pen: test_bit(BTN_TOOL_PEN),
        tool_rubber: test_bit(BTN_TOOL_RUBBER),
        touch: test_bit(BTN_TOUCH),
        finger_touch: false,
        folio_closed: false,
        power_pressed: false,
    }
}

fn query_key_bit(fd: RawFd, code: u16) -> bool {
    let mut key_bits = [0u8; 96];
    // SAFETY: EVIOCGKEY(96) writes at most 96 bytes into `key_bits`.
    let rc = unsafe { libc::ioctl(fd, EVIOCGKEY_96, key_bits.as_mut_ptr()) };
    if rc < 0 {
        return false;
    }
    let idx = usize::from(code / 8);
    let mask = 1u8 << (code % 8);
    key_bits.get(idx).is_some_and(|&b| (b & mask) != 0)
}

fn query_sw_lid(folio_fd: RawFd) -> bool {
    let mut bits = [0u8; 8];
    // SAFETY: EVIOCGSW(8) writes at most 8 bytes into `bits`.
    let rc = unsafe { libc::ioctl(folio_fd, EVIOCGSW_8, bits.as_mut_ptr()) };
    rc >= 0 && bits.first().is_some_and(|&b| (b & 1) != 0)
}

fn drain_touch_fd(fd: RawFd, pen: &mut PhysicalPen) -> bool {
    let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::input_event>();
    let mut changed = false;
    loop {
        // SAFETY: Non-blocking read of `input_event` from /dev/input/event3.
        let n = unsafe { libc::read(fd, (&raw mut ev).cast::<libc::c_void>(), sz) };
        if n < 0 || usize::try_from(n).unwrap_or(0) < sz {
            break;
        }
        if ev.type_ == EV_KEY && ev.code == BTN_TOUCH {
            pen.finger_touch = ev.value != 0;
            changed = true;
        }
    }
    changed
}

fn drain_folio_fd(fd: RawFd, pen: &mut PhysicalPen) -> bool {
    let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::input_event>();
    let mut changed = false;
    loop {
        // SAFETY: Non-blocking read of `input_event` from /dev/input/event1.
        let n = unsafe { libc::read(fd, (&raw mut ev).cast::<libc::c_void>(), sz) };
        if n < 0 || usize::try_from(n).unwrap_or(0) < sz {
            break;
        }
        if ev.type_ == EV_SW && ev.code == SW_LID {
            pen.folio_closed = ev.value != 0;
            changed = true;
        }
    }
    changed
}

fn drain_power_fd(fd: RawFd, pen: &mut PhysicalPen) -> bool {
    let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::input_event>();
    let mut changed = false;
    loop {
        // SAFETY: Non-blocking read of `input_event` from /dev/input/event0.
        let n = unsafe { libc::read(fd, (&raw mut ev).cast::<libc::c_void>(), sz) };
        if n < 0 || usize::try_from(n).unwrap_or(0) < sz {
            break;
        }
        if ev.type_ == EV_KEY && ev.code == KEY_POWER {
            pen.power_pressed = ev.value != 0;
            changed = true;
        }
    }
    changed
}

/// Installs the default-kill `seccomp-bpf` allowlist for `AUDIT_ARCH_AARCH64`.
fn install_seccomp_sandbox(
    evdev_fd: RawFd,
    power_fd: Option<RawFd>,
    folio_fd: Option<RawFd>,
    touch_fd: Option<RawFd>,
) -> Result<(), i32> {
    const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

    // BPF instruction opcodes
    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_ALU: u16 = 0x04;
    const BPF_AND: u16 = 0x50;
    const BPF_K: u16 = 0x00;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_RET: u16 = 0x06;

    // Offsets into struct seccomp_data
    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG0_LO: u32 = 16;
    const OFF_ARG1_LO: u32 = 24;
    const OFF_ARG2_LO: u32 = 32;

    // aarch64 Linux syscall numbers
    const SYS_IOCTL: u32 = 29;
    const SYS_OPENAT: u32 = 56;
    const SYS_MMAP: u32 = 222;
    const SYS_MPROTECT: u32 = 226;
    const ALLOW_NRS: &[u32] = &[
        21,  // epoll_ctl
        22,  // epoll_pwait
        27,  // inotify_add_watch
        28,  // inotify_rm_watch
        57,  // close
        61,  // getdents64
        63,  // read
        64,  // write
        67,  // pread64 (read-only screen capture)
        79,  // newfstatat
        80,  // fstat
        86,  // timerfd_settime
        93,  // exit
        94,  // exit_group
        113, // clock_gettime
        139, // rt_sigreturn
        214, // brk (musl allocator)
        215, // munmap (musl allocator)
        216, // mremap (musl allocator)
        233, // madvise (musl allocator)
        291, // statx
        441, // epoll_pwait2
    ];

    let stmt = |code: u16, k: u32| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code: u16, k: u32, jt: u8, jf: u8| libc::sock_filter { code, jt, jf, k };

    let mut prog: Vec<libc::sock_filter> = Vec::with_capacity(80);
    // 1. Verify architecture == AUDIT_ARCH_AARCH64; else KILL.
    prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
    prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_AARCH64, 1, 0));
    prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

    // 2. Load syscall number.
    prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));

    // 3. Unconditionally allowed steady-state syscalls.
    for &nr in ALLOW_NRS {
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }

    // 4. `mmap` & `mprotect`: allowed ONLY without PROT_EXEC (musl mallocng slab/meta allocation).
    for sys_nr in [SYS_MMAP, SYS_MPROTECT] {
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, sys_nr, 0, 5));
        prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG2_LO)); // prot
        prog.push(stmt(BPF_ALU | BPF_AND | BPF_K, libc::PROT_EXEC as u32));
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 1));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));
    }

    // 5. `openat`: allowed ONLY when `(flags & ~allowed_mask) == O_RDONLY (0)`.
    let allowed_open_flags = (libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | libc::O_DIRECTORY
        | libc::O_NOFOLLOW
        | libc::O_LARGEFILE) as u32;
    let forbidden_open_flags = !allowed_open_flags;
    prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
    prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, SYS_OPENAT, 0, 4));
    prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG2_LO));
    prog.push(stmt(BPF_ALU | BPF_AND | BPF_K, forbidden_open_flags));
    prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 1));
    prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));

    // 6. `ioctl`: restricted strictly to EVIOCGKEY/EVIOCGSW on the opened input fds.
    let mut ioctl_rules: Vec<(RawFd, libc::Ioctl)> = Vec::with_capacity(4);
    ioctl_rules.push((evdev_fd, EVIOCGKEY_96));
    if let Some(fd) = power_fd {
        ioctl_rules.push((fd, EVIOCGKEY_96));
    }
    if let Some(fd) = folio_fd {
        ioctl_rules.push((fd, EVIOCGSW_8));
    }
    if let Some(fd) = touch_fd {
        ioctl_rules.push((fd, EVIOCGKEY_96));
    }
    let ioctl_skip = u8::try_from(ioctl_rules.len().saturating_mul(5)).map_err(|_| libc::EINVAL)?;
    prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
    prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, SYS_IOCTL, 0, ioctl_skip));
    for (fd, req) in ioctl_rules {
        prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, fd as u32, 0, 3));
        prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG1_LO));
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, req as u32, 0, 1));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }

    // 6. Default: kill process.
    prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

    let fprog = libc::sock_fprog {
        len: u16::try_from(prog.len()).map_err(|_| libc::EINVAL)?,
        filter: prog.as_mut_ptr(),
    };

    // SAFETY: Standard Linux PR_SET_NO_NEW_PRIVS + PR_SET_SECCOMP(SECCOMP_MODE_FILTER).
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(errno());
        }
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const fprog,
        ) < 0
        {
            return Err(errno());
        }
    }
    Ok(())
}

fn create_epoll() -> Result<OwnedFd, i32> {
    // SAFETY: Standard Linux epoll_create1.
    let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if fd < 0 {
        Err(errno())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn epoll_add(epfd: RawFd, fd: RawFd, events: i32, token: u64) -> Result<(), i32> {
    let mut ev = libc::epoll_event {
        events: events as u32,
        u64: token,
    };
    // SAFETY: Valid epoll_ctl ADD.
    if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &raw mut ev) } < 0 {
        Err(errno())
    } else {
        Ok(())
    }
}

fn epoll_del(epfd: RawFd, fd: RawFd) -> Result<(), i32> {
    // SAFETY: Valid epoll_ctl DEL.
    if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) } < 0 {
        Err(errno())
    } else {
        Ok(())
    }
}

fn create_signalfd() -> Result<OwnedFd, i32> {
    // SAFETY: Block SIGTERM/SIGINT/SIGHUP and route them through signalfd.
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut mask);
        libc::sigaddset(&raw mut mask, libc::SIGTERM);
        libc::sigaddset(&raw mut mask, libc::SIGINT);
        libc::sigaddset(&raw mut mask, libc::SIGHUP);
        if libc::sigprocmask(libc::SIG_BLOCK, &raw const mask, std::ptr::null_mut()) < 0 {
            return Err(errno());
        }
        let fd = libc::signalfd(-1, &raw const mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
        if fd < 0 {
            Err(errno())
        } else {
            Ok(OwnedFd::from_raw_fd(fd))
        }
    }
}

fn create_timerfd() -> Result<OwnedFd, i32> {
    // SAFETY: CLOCK_BOOTTIME timerfd counts suspend toward watchdog timeout.
    let fd = unsafe {
        libc::timerfd_create(
            libc::CLOCK_BOOTTIME,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(errno())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn create_inotify() -> Result<OwnedFd, i32> {
    // SAFETY: Standard inotify_init1.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        Err(errno())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn add_inotify_watch(ifd: RawFd, path: &Path, mask: u32) -> Result<i32, i32> {
    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
    // SAFETY: Valid inotify fd and NUL-terminated path.
    let wd = unsafe { libc::inotify_add_watch(ifd, cpath.as_ptr(), mask) };
    if wd < 0 {
        Err(errno())
    } else {
        Ok(wd)
    }
}

fn open_evdev(path: &str, allow_write: bool) -> Result<OwnedFd, i32> {
    let cpath = CString::new(path).map_err(|_| libc::EINVAL)?;
    let mode = if allow_write {
        libc::O_RDWR
    } else {
        libc::O_RDONLY
    };
    // SAFETY: Open /dev/input/event2 before seccomp is installed.
    let fd = unsafe {
        libc::openat(
            libc::AT_FDCWD,
            cpath.as_ptr(),
            mode | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(errno())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn set_nonblocking(fd: RawFd) -> Result<(), i32> {
    // SAFETY: Standard fcntl O_NONBLOCK update.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(errno());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(errno());
        }
    }
    Ok(())
}

fn read_fd(fd: RawFd, buf: &mut [u8]) -> Result<usize, IoError> {
    // SAFETY: Valid fd and mutable buffer slice.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
    if n < 0 {
        Err(map_errno(errno()))
    } else {
        Ok(usize::try_from(n).unwrap_or(0))
    }
}

fn map_errno(e: i32) -> IoError {
    match e {
        libc::EAGAIN => IoError::WouldBlock,
        libc::EINTR => IoError::Interrupted,
        libc::EPIPE => IoError::BrokenPipe,
        _ => IoError::Other,
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Locates `xochitl`'s live `1632x2160` BGRA canvas immediately following `/dev/dri/card0`
/// and opens `/proc/<pid>/mem` strictly `O_RDONLY | O_CLOEXEC`.
fn open_xochitl_screen_mem() -> Option<(OwnedFd, u64)> {
    let proc_entries = fs::read_dir("/proc").ok()?;
    let mut xochitl_pid: Option<String> = None;
    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let s = name.to_str()?;
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm_path = format!("/proc/{s}/comm");
        if let Ok(comm) = fs::read_to_string(comm_path) {
            if comm.trim() == "xochitl" {
                xochitl_pid = Some(s.to_string());
                break;
            }
        }
    }
    let pid = xochitl_pid?;
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let mut saw_dri = false;
    let mut fb_addr: Option<u64> = None;
    for line in maps.lines() {
        if line.contains("/dev/dri/card0") {
            saw_dri = true;
            continue;
        }
        if saw_dri {
            let range = line.split_whitespace().next()?;
            let (start_hex, end_hex) = range.split_once('-')?;
            let start = u64::from_str_radix(start_hex, 16).ok()?;
            let end = u64::from_str_radix(end_hex, 16).ok()?;
            let size = end.saturating_sub(start);
            if (13_900_000..=14_500_000).contains(&size) {
                fb_addr = Some(start);
                break;
            }
            saw_dri = false;
        }
    }
    let addr = fb_addr?;
    let mem_path = CString::new(format!("/proc/{pid}/mem")).ok()?;
    // SAFETY: Open /proc/<pid>/mem strictly O_RDONLY | O_CLOEXEC before seccomp is installed.
    let fd = unsafe {
        libc::openat(
            libc::AT_FDCWD,
            mem_path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    Some((unsafe { OwnedFd::from_raw_fd(fd) }, addr))
}
