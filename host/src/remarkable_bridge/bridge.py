"""Programmatic `Bridge` client over a single Paramiko SSH connection."""

from __future__ import annotations

import contextlib
import hashlib
import logging
import os
import queue
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Iterable, Iterator, Literal, Protocol, Sequence

import paramiko

from remarkable_bridge.canvas import Canvas, svg_to_strokes, toolbar_slot_center
from remarkable_bridge.protocol import (
    HEADER_SIZE,
    MAGIC,
    MAX_FRAME_SIZE,
    PROTO_VERSION,
    AckEvent,
    AckStatus,
    DeviceErrorEvent,
    DeviceEvent,
    DrawTool,
    PenStateEvent,
    PenStateKind,
    Point,
    PongEvent,
    ReadyEvent,
    RmFileEvent,
    ScreenFrameEvent,
    UiStateEvent,
    decode_device_message,
    decode_header,
    encode_abort,
    encode_capture_screen,
    encode_draw_strokes,
    encode_ping,
    split_strokes_into_batches,
    strokes_screen_to_stylus,
)
from remarkable_bridge.text import TextWriter, text_to_strokes

logger = logging.getLogger("remarkable_bridge")

_HANDSHAKE_SCAN_LIMIT = 4096

SelectableTool = Literal["pen1", "pen2", "eraser", "text", "selection"]
_SELECTABLE_TOOLS = frozenset({"pen1", "pen2", "eraser", "text", "selection"})


class BridgeError(RuntimeError):
    """Raised on connection, deploy, safety, or protocol errors."""


def _load_dotenv_fallback() -> dict[str, str]:
    repo_root = Path(__file__).resolve().parents[3]
    for candidate in (Path.cwd() / ".env", repo_root / ".env"):
        if candidate.is_file():
            vals: dict[str, str] = {}
            for raw_line in candidate.read_text(encoding="utf-8").splitlines():
                line = raw_line.strip()
                if not line or line.startswith("#") or "=" not in line:
                    continue
                k, v = line.split("=", 1)
                vals[k.strip()] = v.strip().strip('"').strip("'")
            return vals
    return {}


def _default_device_bin() -> Path | None:
    repo_root = Path(__file__).resolve().parents[3]
    candidate = (
        repo_root
        / "device"
        / "target"
        / "aarch64-unknown-linux-musl"
        / "release"
        / "rm-bridge-daemon"
    )
    return candidate if candidate.is_file() else None


@dataclass(frozen=True, slots=True)
class BridgeConfig:
    host: str
    password: str
    user: str = "root"
    port: int = 22
    device_bin: Path | None = None
    allow_write: bool = False
    allow_screen: bool = False
    connect_timeout_s: float = 10.0
    heartbeat_interval_s: float = 5.0
    command_timeout_s: float = 15.0

    @classmethod
    def from_env(
        cls,
        *,
        allow_write: bool = False,
        allow_screen: bool = False,
    ) -> BridgeConfig:
        dotenv = _load_dotenv_fallback()

        def _get(key: str, default: str = "") -> str:
            return os.environ.get(key) or dotenv.get(key, default)

        host = _get("REMARKABLE_HOST").strip()
        password = _get("REMARKABLE_SSH_PASSWORD")
        if not host:
            raise BridgeError("REMARKABLE_HOST is not set (check .env)")
        if not password:
            raise BridgeError("REMARKABLE_SSH_PASSWORD is not set (check .env)")
        user = _get("REMARKABLE_SSH_USER", "root").strip() or "root"
        port = int(_get("REMARKABLE_SSH_PORT", "22") or "22")
        bin_env = _get("REMARKABLE_DEVICE_BIN").strip()
        device_bin = Path(bin_env) if bin_env else _default_device_bin()
        return cls(
            host=host,
            password=password,
            user=user,
            port=port,
            device_bin=device_bin,
            allow_write=allow_write,
            allow_screen=allow_screen,
        )


class ByteStreamTransport(Protocol):
    """Minimal bidirectional byte stream abstraction (Paramiko channel or test pipe)."""

    def read_stdout(self, n: int) -> bytes: ...
    def write_stdin(self, data: bytes) -> None: ...
    def read_stderr_nonblock(self) -> bytes: ...
    def close(self) -> None: ...


class _ParamikoTransport:
    def __init__(self, config: BridgeConfig, binary_bytes: bytes) -> None:
        self._client = paramiko.SSHClient()
        self._client.set_missing_host_key_policy(paramiko.AutoAddPolicy())
        self._client.connect(
            config.host,
            port=config.port,
            username=config.user,
            password=config.password,
            timeout=config.connect_timeout_s,
            look_for_keys=False,
            allow_agent=False,
        )
        transport = self._client.get_transport()
        if transport is None:
            self._client.close()
            raise BridgeError("Paramiko transport unavailable after connect")
        transport.set_keepalive(int(max(1.0, config.heartbeat_interval_s)))

        try:
            self._chan = transport.open_session(timeout=config.connect_timeout_s)
            self._chan.settimeout(config.connect_timeout_s)
            cmd = build_deploy_command(
                binary_bytes,
                allow_write=config.allow_write,
                allow_screen=config.allow_screen,
            )
            self._chan.exec_command(cmd)
            self._chan.sendall(binary_bytes)
            self._stdout = self._chan.makefile("rb")
        except Exception:
            self._client.close()
            raise

    def clear_timeout(self) -> None:
        self._chan.settimeout(None)

    def read_stdout(self, n: int) -> bytes:
        return self._stdout.read(n)

    def write_stdin(self, data: bytes) -> None:
        self._chan.sendall(data)

    def read_stderr_nonblock(self) -> bytes:
        if self._chan.recv_stderr_ready():
            return self._chan.recv_stderr(4096)
        return b""

    def close(self) -> None:
        try:
            self._chan.close()
        finally:
            self._client.close()


def build_deploy_command(
    binary_bytes: bytes,
    *,
    allow_write: bool = False,
    allow_screen: bool = False,
) -> str:
    """Builds the BusyBox-safe single-SSH RAM-only upload & exec shell command."""
    size = len(binary_bytes)
    if size == 0:
        raise ValueError("Device daemon binary is empty")
    sha = hashlib.sha256(binary_bytes).hexdigest()
    flags = ""
    if allow_write:
        flags += " --allow-write"
    if allow_screen:
        flags += " --allow-screen"
    return (
        'umask 077; f=/tmp/rm-bridge.$$; trap \'rm -f "$f"\' EXIT INT TERM HUP; '
        f'dd of="$f" bs=65536 count={size} iflag=count_bytes,fullblock 2>/dev/null '
        f'&& [ "$(wc -c < "$f")" -eq {size} ] '
        f'&& printf \'%s  %s\\n\' \'{sha}\' "$f" | sha256sum -c - >/dev/null '
        f'&& chmod 700 "$f" '
        f'&& exec "$f" "$f"{flags}'
    )


class Bridge:
    """Context manager managing the ephemeral Paper Pro daemon and binary protocol."""

    def __init__(
        self,
        *,
        config: BridgeConfig | None = None,
        transport: ByteStreamTransport | None = None,
        event_queue_size: int = 256,
    ) -> None:
        if config is None and transport is None:
            config = BridgeConfig.from_env()
        self._config = config or BridgeConfig(host="mock", password="")
        self._injected_transport = transport
        self._transport: ByteStreamTransport | None = None
        self._events: queue.Queue[DeviceEvent | None] = queue.Queue(maxsize=event_queue_size)
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._pending: dict[int, tuple[threading.Event, list[DeviceEvent]]] = {}
        self._seq = 0
        self._stop = threading.Event()
        self._reader_thread: threading.Thread | None = None
        self._heartbeat_thread: threading.Thread | None = None
        self._ui_cond = threading.Condition()
        self._ui_state: UiStateEvent | None = None
        self._pen_state: PenStateKind = PenStateKind.IDLE
        self._latest_rm_file: RmFileEvent | None = None
        self._ready: ReadyEvent | None = None
        self._last_erase_at: float | None = None

    @classmethod
    def connect(
        cls,
        *,
        allow_write: bool = False,
        allow_screen: bool = False,
        config: BridgeConfig | None = None,
    ) -> Bridge:
        cfg = config or BridgeConfig.from_env(allow_write=allow_write, allow_screen=allow_screen)
        return cls(config=cfg)

    def __enter__(self) -> Bridge:
        if self._injected_transport is not None:
            self._transport = self._injected_transport
        else:
            if self._config.device_bin is None or not self._config.device_bin.is_file():
                raise BridgeError(
                    "Set REMARKABLE_DEVICE_BIN to the compiled aarch64-musl rm-bridge-daemon binary"
                )
            binary = self._config.device_bin.read_bytes()
            self._transport = _ParamikoTransport(self._config, binary)

        try:
            self._ready = self._read_handshake()
            if isinstance(self._transport, _ParamikoTransport):
                self._transport.clear_timeout()
        except Exception:
            if self._transport is not None:
                try:
                    self._transport.close()
                finally:
                    self._transport = None
            raise

        self._stop.clear()
        self._reader_thread = threading.Thread(
            target=self._reader_loop, name="rm-bridge-reader", daemon=True
        )
        self._reader_thread.start()
        if self._config.heartbeat_interval_s > 0:
            self._heartbeat_thread = threading.Thread(
                target=self._heartbeat_loop, name="rm-bridge-heartbeat", daemon=True
            )
            self._heartbeat_thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()

    def close(self) -> None:
        with self._pending_lock:
            self._stop.set()
            transport = self._transport
            self._transport = None
            for waiter, _ in self._pending.values():
                waiter.set()
        with self._ui_cond:
            self._ui_cond.notify_all()
        if transport is not None:
            try:
                transport.close()
            except Exception:
                pass
        if (
            self._reader_thread is not None
            and self._reader_thread.is_alive()
            and self._reader_thread is not threading.current_thread()
        ):
            self._reader_thread.join(timeout=2.0)
        if (
            self._heartbeat_thread is not None
            and self._heartbeat_thread.is_alive()
            and self._heartbeat_thread is not threading.current_thread()
        ):
            self._heartbeat_thread.join(timeout=2.0)

    # --- Live state & events ---

    @property
    def is_connected(self) -> bool:
        return self._transport is not None and not self._stop.is_set()

    @property
    def ready(self) -> ReadyEvent | None:
        return self._ready

    @property
    def ui_state(self) -> UiStateEvent | None:
        with self._ui_cond:
            return self._ui_state

    @property
    def pen_state(self) -> PenStateKind:
        with self._ui_cond:
            return self._pen_state

    @property
    def latest_rm_file(self) -> RmFileEvent | None:
        with self._ui_cond:
            return self._latest_rm_file

    @property
    def can_draw(self) -> bool:
        with self._ui_cond:
            return (
                self._pen_state == PenStateKind.IDLE
                and self._ui_state is not None
                and self._ui_state.status == "verified"
                and self._ui_state.can_draw
            )

    def wait_ui_state(
        self,
        predicate: Callable[[UiStateEvent], bool] | None = None,
        *,
        timeout: float = 3.0,
    ) -> UiStateEvent:
        """Waits until live `ui_state` satisfies `predicate` (default: `status == 'verified'`)."""
        check = predicate or (lambda s: s.status == "verified")
        deadline = time.monotonic() + timeout
        with self._ui_cond:
            while True:
                if self._ui_state is not None and check(self._ui_state):
                    return self._ui_state
                if self._stop.is_set():
                    raise BridgeError("Bridge disconnected while waiting for UI state")
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise BridgeError(
                        f"Timed out waiting for UI state (last={self._ui_state!r})"
                    )
                self._ui_cond.wait(timeout=remaining)

    def events(self, timeout: float | None = None) -> Iterator[DeviceEvent]:
        """Yields unsolicited `UI_STATE`, `PEN_STATE`, `RM_FILE`, and `DEVICE_ERROR` events."""
        while not self._stop.is_set():
            try:
                ev = self._events.get(timeout=timeout if timeout is not None else 0.5)
            except queue.Empty:
                if timeout is not None:
                    return
                continue
            if ev is None:
                return
            yield ev

    # --- Transport & capture ---

    def ping(self) -> None:
        ev = self._send_and_wait(encode_ping)
        if not isinstance(ev, PongEvent):
            raise BridgeError(f"Expected PONG, got {ev!r}")

    def abort(self) -> AckStatus:
        ev = self._send_and_wait(encode_abort)
        if not isinstance(ev, AckEvent):
            raise BridgeError(f"Expected ACK, got {ev!r}")
        return ev.status

    def capture_screen(self, *, color: bool = False) -> ScreenFrameEvent:
        """Captures an on-demand 810x1080 live screenshot (grayscale or RGB332)."""
        ev = self._send_and_wait(lambda seq: encode_capture_screen(seq, color=color))
        if isinstance(ev, ScreenFrameEvent):
            return ev
        if isinstance(ev, AckEvent):
            raise BridgeError(f"CAPTURE_SCREEN rejected: {ev.status.name}")
        raise BridgeError(f"Expected SCREEN_FRAME, got {ev!r}")

    # --- Safe tool & UI control ---

    def tap(self, x: float, y: float, *, delay_us: int = 6000) -> AckStatus:
        """Performs a short stylus tap at canonical `810x1080` screen pixel `(x, y)`."""
        pt = Point(int(round(x)), int(round(y)), 4095)
        return self.draw(
            [[pt, pt, pt]], tool=DrawTool.PEN, delay_us=delay_us, resample_raw_step=0.0
        )

    def ensure_tool(self, tool: SelectableTool, *, timeout: float = 3.0) -> UiStateEvent:
        """Idempotently activates `tool` without ever double-tapping an active pen slot."""
        if tool not in _SELECTABLE_TOOLS:
            raise ValueError(
                f"Tool {tool!r} is not selectable; expected one of {sorted(_SELECTABLE_TOOLS)}"
            )
        ui = self.wait_ui_state(timeout=timeout)
        if not ui.notebook_open:
            raise BridgeError("Cannot select tool: tablet is not on a notebook page")
        if ui.drawer_open:
            raise BridgeError("Cannot select tool: a toolbar drawer is currently open")
        if ui.active_tool == tool:
            return ui
        if not ui.toolbar_open or ui.toolbar_dock == "none":
            raise BridgeError("Cannot select tool: toolbar is collapsed")

        cx, cy = toolbar_slot_center(tool, dock=ui.toolbar_dock)
        status = self.tap(cx, cy)
        if status != AckStatus.OK:
            raise BridgeError(f"Tap to select {tool!r} returned {status.name}")
        return self.wait_ui_state(
            lambda s: s.status == "verified" and s.active_tool == tool,
            timeout=timeout,
        )

    @contextlib.contextmanager
    def using_tool(
        self,
        tool: SelectableTool,
        *,
        restore: bool = True,
        timeout: float = 3.0,
    ) -> Iterator[UiStateEvent]:
        """Activates `tool` (no-op if already active), verifies safety, and optionally restores previous tool."""
        initial = self.wait_ui_state(timeout=timeout)
        prev = initial.active_tool
        ui = self.ensure_tool(tool, timeout=timeout)
        try:
            if tool in ("pen1", "pen2") and not ui.can_draw:
                raise BridgeError(f"Cannot draw with {tool!r}: {ui!r}")
            yield ui
        finally:
            if restore and prev in _SELECTABLE_TOOLS and prev != tool:
                try:
                    self.ensure_tool(prev, timeout=timeout)  # type: ignore[arg-type]
                except BridgeError:
                    logger.debug("Best-effort restore to %s skipped", prev)

    def _tap_toolbar_action(self, action: Literal["undo", "redo"], *, timeout: float = 3.0) -> AckStatus:
        ui = self.wait_ui_state(timeout=timeout)
        if not ui.notebook_open or not ui.toolbar_open or ui.drawer_open:
            raise BridgeError(f"Cannot {action}: notebook toolbar is not open and unobstructed")
        cx, cy = toolbar_slot_center(action, dock=ui.toolbar_dock)
        return self.tap(cx, cy)

    def undo(self, *, timeout: float = 3.0) -> AckStatus:
        return self._tap_toolbar_action("undo", timeout=timeout)

    def redo(self, *, timeout: float = 3.0) -> AckStatus:
        return self._tap_toolbar_action("redo", timeout=timeout)

    # --- Drawing ---

    def draw(
        self,
        strokes: Canvas | Iterable[Sequence[Point]],
        *,
        tool: DrawTool = DrawTool.PEN,
        delay_us: int = 200,
        raw: bool = False,
        resample_raw_step: float = 24.0,
    ) -> AckStatus:
        """Draws a `Canvas` or stroke list in canonical `810x1080` pixels (or raw stylus units if `raw=True`)."""
        if tool == DrawTool.PEN and self._last_erase_at is not None and self._injected_transport is None:
            rem = 1.8 - (time.monotonic() - self._last_erase_at)
            if rem > 0.0:
                time.sleep(rem)
            self._last_erase_at = None
        seq: Iterable[Sequence[Point]] = strokes.strokes if isinstance(strokes, Canvas) else strokes
        wire_strokes = (
            seq
            if raw
            else strokes_screen_to_stylus(seq, resample_raw_step=resample_raw_step)
        )
        batches = split_strokes_into_batches(wire_strokes, max_points=1500)
        last = AckStatus.OK
        for batch in batches:
            batch_pts = sum(len(s) for s in batch)
            est_s = (batch_pts * max(1, delay_us)) / 1_000_000.0
            timeout = max(self._config.command_timeout_s, est_s + 8.0)
            ev = self._send_and_wait(
                lambda s_id, b=batch: encode_draw_strokes(
                    s_id, b, tool=tool, delay_us=delay_us
                ),
                timeout_s=timeout,
            )
            if not isinstance(ev, AckEvent):
                raise BridgeError(f"Expected ACK, got {ev!r}")
            if tool == DrawTool.RUBBER:
                self._last_erase_at = time.monotonic()
            last = ev.status
            if last != AckStatus.OK:
                return last
        return last

    def draw_text(
        self,
        text: str,
        *,
        x: float,
        y: float,
        size: float = 32.0,
        font: str | None = None,
        max_width: float | None = None,
        delay_us: int = 200,
    ) -> AckStatus:
        """Draws multi-line single-stroke Hershey text in canonical `810x1080` pixels."""
        strokes = text_to_strokes(text, x=x, y=y, size=size, font=font, max_width=max_width)
        return self.draw(strokes, tool=DrawTool.PEN, delay_us=delay_us)

    def draw_svg(
        self,
        svg_xml: str,
        *,
        x: float,
        y: float,
        width: float,
        height: float | None = None,
        delay_us: int = 200,
    ) -> AckStatus:
        """Renders an arbitrary SVG string into canonical `810x1080` screen pixels."""
        strokes = svg_to_strokes(svg_xml, x=x, y=y, width=width, height=height)
        return self.draw(strokes, tool=DrawTool.PEN, delay_us=delay_us)

    def text_writer(
        self,
        *,
        x: float,
        y: float,
        size: float = 32.0,
        font: str | None = None,
        max_width: float | None = None,
        delay_us: int = 200,
    ) -> TextWriter:
        return TextWriter(
            x=x,
            y=y,
            size=size,
            font=font,
            max_width=max_width,
            send_fn=lambda strokes: self.draw(strokes, tool=DrawTool.PEN, delay_us=delay_us),
        )

    def erase_rect(
        self,
        x0: int,
        y0: int,
        x1: int,
        y1: int,
        *,
        step_y: int = 12,
        delay_us: int = 1000,
    ) -> AckStatus:
        """Fast `DrawTool.RUBBER` sweep across canonical `810x1080` rectangle `[x0..x1, y0..y1]`."""
        pts: list[Point] = []
        for idx, y in enumerate(range(min(y0, y1), max(y0, y1) + 1, max(4, step_y))):
            if idx % 2 == 0:
                pts.extend([Point(x0, y, 4095), Point(x1, y, 4095)])
            else:
                pts.extend([Point(x1, y, 4095), Point(x0, y, 4095)])
        if not pts:
            return AckStatus.OK
        return self.draw(
            [pts], tool=DrawTool.RUBBER, delay_us=delay_us, resample_raw_step=320.0
        )

    # --- Internal framing & threads ---

    def _next_seq(self) -> int:
        with self._pending_lock:
            self._seq += 1
            return self._seq

    def _send_and_wait(self, build_frame, *, timeout_s: float | None = None) -> DeviceEvent:
        waiter = threading.Event()
        slot: list[DeviceEvent] = []
        with self._pending_lock:
            transport = self._transport
            if self._stop.is_set() or transport is None:
                raise BridgeError("Bridge is not connected")
            self._seq += 1
            seq = self._seq
            self._pending[seq] = (waiter, slot)
        try:
            frame = build_frame(seq)
            with self._write_lock:
                transport.write_stdin(frame)
            eff_timeout = self._config.command_timeout_s if timeout_s is None else timeout_s
            if not waiter.wait(timeout=eff_timeout):
                raise BridgeError(f"Timed out waiting for response to seq={seq}")
            if not slot:
                raise BridgeError("Connection closed while awaiting response")
            return slot[0]
        finally:
            with self._pending_lock:
                self._pending.pop(seq, None)

    def _read_exact(self, n: int) -> bytes:
        assert self._transport is not None
        buf = bytearray()
        while len(buf) < n:
            chunk = self._transport.read_stdout(n - len(buf))
            if not chunk:
                raise EOFError("Device stdout closed")
            buf.extend(chunk)
        return bytes(buf)

    def _read_handshake(self) -> ReadyEvent:
        assert self._transport is not None
        scanned = bytearray()
        while len(scanned) < _HANDSHAKE_SCAN_LIMIT:
            b = self._transport.read_stdout(1)
            if not b:
                raise BridgeError("EOF before RMB1 handshake")
            scanned.extend(b)
            if scanned.endswith(MAGIC):
                break
        else:
            raise BridgeError("Did not find RMB1 handshake within 4 KiB")

        msg_type, seq, length = decode_header(self._read_exact(HEADER_SIZE))
        if length > MAX_FRAME_SIZE:
            raise BridgeError(f"Handshake frame too large: {length} > {MAX_FRAME_SIZE}")
        payload = self._read_exact(length) if length else b""
        ev = decode_device_message(msg_type, seq, payload)
        if isinstance(ev, DeviceErrorEvent):
            raise BridgeError(f"Device startup error: {ev.code.name}")
        if not isinstance(ev, ReadyEvent):
            raise BridgeError(f"Expected READY after magic, got {ev!r}")
        if ev.proto_version != PROTO_VERSION:
            raise BridgeError(
                f"Protocol version mismatch: device={ev.proto_version}, host={PROTO_VERSION}"
            )
        return ev

    def _enqueue_event(self, ev: DeviceEvent | None) -> None:
        try:
            self._events.put_nowait(ev)
        except queue.Full:
            try:
                self._events.get_nowait()
            except queue.Empty:
                pass
            try:
                self._events.put_nowait(ev)
            except queue.Full:
                pass

    def _reader_loop(self) -> None:
        transport = self._transport
        if transport is None:
            return
        try:
            while not self._stop.is_set():
                err_bytes = transport.read_stderr_nonblock()
                if err_bytes:
                    logger.debug("device stderr: %s", err_bytes.decode(errors="replace").strip())
                hdr = self._read_exact(HEADER_SIZE)
                msg_type, seq, length = decode_header(hdr)
                if length > MAX_FRAME_SIZE:
                    raise BridgeError(f"Device frame too large: {length} > {MAX_FRAME_SIZE}")
                payload = self._read_exact(length) if length else b""
                ev = decode_device_message(msg_type, seq, payload)

                if isinstance(ev, (AckEvent, PongEvent, ScreenFrameEvent)):
                    with self._pending_lock:
                        entry = self._pending.get(ev.seq)
                    if entry is not None:
                        waiter, slot = entry
                        slot.append(ev)
                        waiter.set()
                elif isinstance(ev, (RmFileEvent, PenStateEvent, DeviceErrorEvent, UiStateEvent)):
                    with self._ui_cond:
                        if isinstance(ev, PenStateEvent):
                            self._pen_state = ev.state
                        elif isinstance(ev, RmFileEvent):
                            self._latest_rm_file = ev
                        elif isinstance(ev, UiStateEvent):
                            self._ui_state = ev
                            self._ui_cond.notify_all()
                    self._enqueue_event(ev)
        except (EOFError, OSError):
            pass
        except (ValueError, BridgeError) as exc:
            logger.warning("Bridge reader stopping on protocol error: %s", exc)
        finally:
            with self._pending_lock:
                self._stop.set()
                for waiter, _ in self._pending.values():
                    waiter.set()
            with self._ui_cond:
                self._ui_cond.notify_all()
            self._enqueue_event(None)

    def _heartbeat_loop(self) -> None:
        while not self._stop.wait(self._config.heartbeat_interval_s):
            try:
                self.ping()
            except Exception as exc:
                if not self._stop.is_set():
                    logger.warning("Bridge heartbeat failed; closing connection: %s", exc)
                    self.close()
                return
