"""Binary wire protocol codec matching `device/core/src/protocol.rs`."""

from __future__ import annotations

import struct
import zlib
from dataclasses import dataclass
from enum import IntEnum
from typing import Iterable, Sequence

MAGIC = b"RMB1"
PROTO_VERSION = 1
HEADER_STRUCT = struct.Struct("<BII")
HEADER_SIZE = HEADER_STRUCT.size  # 9 bytes
POINT_STRUCT = struct.Struct("<HHHhh")
POINT_WIRE_SIZE = POINT_STRUCT.size  # 10 bytes

MAX_FRAME_SIZE = 4 * 1024 * 1024
MAX_STROKES = 512
MAX_POINTS = 4096
READY_FLAG_ALLOW_WRITE = 0x01
READY_FLAG_ALLOW_SCREEN = 0x02
SCREEN_FMT_GRAY8_RLE = 1
SCREEN_FMT_RGB332_RLE = 2

# Device -> Host message types
MSG_READY = 0x01
MSG_PEN_STATE = 0x02
MSG_RM_FILE = 0x03
MSG_ACK = 0x04
MSG_PONG = 0x05
MSG_DEVICE_ERROR = 0x06
MSG_SCREEN_FRAME = 0x07
MSG_UI_STATE = 0x08

# Host -> Device message types
MSG_PING = 0x10
MSG_DRAW_STROKES = 0x11
MSG_ABORT = 0x12
MSG_CAPTURE_SCREEN = 0x13

# Verified reMarkable Paper Pro ABS_* bounds (internal wire units)
ABS_X_MAX = 11_180
ABS_Y_MAX = 15_340
ABS_PRESSURE_MAX = 4096

# Canonical host/MCP screen coordinate space (matches 2x2 downsampled SCREEN_FRAME)
SCREEN_WIDTH = 810
SCREEN_HEIGHT = 1080


class PenStateKind(IntEnum):
    IDLE = 0
    ACTIVE = 1
    YIELDED = 2


class AckStatus(IntEnum):
    OK = 0
    BUSY = 1
    YIELDED = 2
    ABORTED = 3
    READ_ONLY = 4
    BAD_PAYLOAD = 5
    UNKNOWN_TYPE = 6


class DeviceErrorCode(IntEnum):
    FRAME_TOO_LARGE = 1
    FILE_TOO_LARGE = 2
    INOTIFY_OVERFLOW = 3
    ALREADY_RUNNING = 4


class DrawTool(IntEnum):
    PEN = 0
    RUBBER = 1


@dataclass(frozen=True, slots=True)
class Point:
    x: float
    y: float
    pressure: int = 4095
    tilt_x: int = 0
    tilt_y: int = 0


@dataclass(frozen=True, slots=True)
class ReadyEvent:
    proto_version: int
    allow_write: bool
    allow_screen: bool = False


@dataclass(frozen=True, slots=True)
class PenStateEvent:
    state: PenStateKind


@dataclass(frozen=True, slots=True)
class RmFileEvent:
    rel_path: str
    data: bytes


@dataclass(frozen=True, slots=True)
class AckEvent:
    seq: int
    status: AckStatus


@dataclass(frozen=True, slots=True)
class PongEvent:
    seq: int


@dataclass(frozen=True, slots=True)
class DeviceErrorEvent:
    code: DeviceErrorCode


@dataclass(frozen=True, slots=True)
class ScreenFrameEvent:
    seq: int
    width: int
    height: int
    gray_pixels: bytes
    format: int = SCREEN_FMT_GRAY8_RLE
    rgb332_pixels: bytes | None = None


@dataclass(frozen=True, slots=True)
class UiStateEvent:
    """Live UI state pushed by the device `UiStateFsm` (`MSG_UI_STATE`)."""

    status: str  # "unknown" | "stale" | "verified"
    notebook_open: bool
    toolbar_open: bool
    toolbar_dock: str  # "none" | "right" | "bottom"
    zoomed: bool
    drawer_open: bool
    can_draw: bool
    active_tool: str  # "unknown" | "pen1" | "pen2" | "text" | "eraser" | "selection" | "layers"
    pen1_color: str | None
    pen2_color: str | None
    writable_rect: tuple[int, int, int, int]
    pen1_brush: str | None = None
    pen2_brush: str | None = None


DeviceEvent = (
    ReadyEvent
    | PenStateEvent
    | RmFileEvent
    | AckEvent
    | PongEvent
    | DeviceErrorEvent
    | ScreenFrameEvent
    | UiStateEvent
)


def encode_frame(msg_type: int, seq: int, payload: bytes = b"") -> bytes:
    if len(payload) > MAX_FRAME_SIZE:
        raise ValueError(f"Payload too large: {len(payload)} > {MAX_FRAME_SIZE}")
    return HEADER_STRUCT.pack(msg_type, seq, len(payload)) + payload


def encode_ping(seq: int) -> bytes:
    return encode_frame(MSG_PING, seq)


def encode_abort(seq: int) -> bytes:
    return encode_frame(MSG_ABORT, seq)


def encode_capture_screen(seq: int, *, color: bool = False) -> bytes:
    payload = bytes([SCREEN_FMT_RGB332_RLE]) if color else b""
    return encode_frame(MSG_CAPTURE_SCREEN, seq, payload)


def rgb332_to_rgb_tuple(byte: int) -> tuple[int, int, int]:
    """Expands an 8-bit RGB332 pixel into `(r, g, b)` in `0..255`."""
    r = ((byte >> 5) & 0x07) * 255 // 7
    g = ((byte >> 2) & 0x07) * 255 // 7
    b = (byte & 0x03) * 255 // 3
    return (r, g, b)


_RGB332_GRAY_LUT = bytes(
    (r * 77 + g * 150 + b * 29) >> 8
    for r, g, b in (rgb332_to_rgb_tuple(i) for i in range(256))
)
_RGB332_RGB_LUT = tuple(bytes(rgb332_to_rgb_tuple(i)) for i in range(256))


def rgb332_to_gray(rgb332: bytes) -> bytes:
    """Converts packed RGB332 bytes into 8-bit grayscale luma (matching `device/core`)."""
    return rgb332.translate(_RGB332_GRAY_LUT)


def encode_png(
    frame: ScreenFrameEvent,
    *,
    color: bool = True,
    region: tuple[int, int, int, int] | None = None,
) -> bytes:
    """Encodes a `ScreenFrameEvent` (or cropped `[x0, y0, x1, y1]` region) as a PNG."""
    def _chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    w, h = frame.width, frame.height
    if region is not None:
        x0 = max(0, min(w - 1, int(region[0])))
        y0 = max(0, min(h - 1, int(region[1])))
        x1 = max(x0 + 1, min(w, int(region[2])))
        y1 = max(y0 + 1, min(h, int(region[3])))
    else:
        x0, y0, x1, y1 = 0, 0, w, h

    cw, ch = x1 - x0, y1 - y0
    use_rgb = color and frame.rgb332_pixels is not None
    raw = bytearray()
    if use_rgb:
        rgb332 = frame.rgb332_pixels
        assert rgb332 is not None
        lut = _RGB332_RGB_LUT
        for y in range(y0, y1):
            raw.append(0)
            row_start = y * w
            for px in rgb332[row_start + x0 : row_start + x1]:
                raw.extend(lut[px])
        color_type = 2
    else:
        gray = frame.gray_pixels
        for y in range(y0, y1):
            raw.append(0)
            row_start = y * w
            raw.extend(gray[row_start + x0 : row_start + x1])
        color_type = 0

    ihdr = struct.pack(">IIBBBBB", cw, ch, 8, color_type, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _chunk(b"IHDR", ihdr)
        + _chunk(b"IDAT", zlib.compress(bytes(raw), level=1))
        + _chunk(b"IEND", b"")
    )


# Empirically measured Paper Pro digitizer-to-screen offset in 810x1080 pixels
_STYLUS_CAL_OFFSET_X_PX = -1.45
_STYLUS_CAL_OFFSET_Y_PX = 0.70


def screen_to_stylus(
    px: float, py: float, width: int = SCREEN_WIDTH, height: int = SCREEN_HEIGHT
) -> tuple[int, int]:
    """Maps a canonical screen pixel `(px, py)` (`0..810 x 0..1080`) to calibrated raw `(ABS_X, ABS_Y)`."""
    adj_x = px + _STYLUS_CAL_OFFSET_X_PX * (width / SCREEN_WIDTH)
    adj_y = py + _STYLUS_CAL_OFFSET_Y_PX * (height / SCREEN_HEIGHT)
    x = max(0, min(ABS_X_MAX, int(round(adj_x * ABS_X_MAX / width))))
    y = max(0, min(ABS_Y_MAX, int(round(adj_y * ABS_Y_MAX / height))))
    return (x, y)


def strokes_screen_to_stylus(
    strokes: Iterable[Sequence[Point]],
    *,
    width: int = SCREEN_WIDTH,
    height: int = SCREEN_HEIGHT,
    resample_raw_step: float = 24.0,
) -> list[list[Point]]:
    """Maps `810x1080` screen-pixel strokes to raw stylus units for crisp `xochitl` rendering.

    Uses 3-tier curvature stepping (`3.0` hairpin, `4.5` curve, `10.0` straight interior)
    with 1-sample start/end anchors for zero curve bleed at `delay_us=200`. Coarse sweeps
    (`resample_raw_step > 200`, e.g. eraser) bypass precision mode.
    """
    import math

    precision_mode = 0.0 < resample_raw_step <= 200.0
    out: list[list[Point]] = []
    for stroke in strokes:
        raw_verts = [
            Point(
                x=screen_to_stylus(pt.x, pt.y, width, height)[0],
                y=screen_to_stylus(pt.x, pt.y, width, height)[1],
                pressure=pt.pressure,
                tilt_x=pt.tilt_x,
                tilt_y=pt.tilt_y,
            )
            for pt in stroke
        ]
        if not raw_verts:
            continue
        if len(raw_verts) == 1 or resample_raw_step <= 0.0:
            out.append(raw_verts)
            continue

        # Multi-vertex polylines (>= 3 verts): 3-tier curvature-aware stepping.
        if precision_mode and len(raw_verts) >= 3:
            dirs: list[tuple[float, float]] = []
            for a, b in zip(raw_verts, raw_verts[1:]):
                dx, dy = b.x - a.x, b.y - a.y
                d = math.hypot(dx, dy)
                dirs.append((dx / d, dy / d) if d >= 1.0 else (0.0, 0.0))

            dense_c: list[Point] = [raw_verts[0]]
            for seg_i, (prev, nxt) in enumerate(zip(raw_verts, raw_verts[1:])):
                dx, dy = nxt.x - prev.x, nxt.y - prev.y
                dist = math.hypot(dx, dy)
                if dist < 1.0:
                    continue
                min_cos = 1.0
                u = dirs[seg_i]
                if seg_i > 0:
                    up = dirs[seg_i - 1]
                    min_cos = min(min_cos, up[0] * u[0] + up[1] * u[1])
                if seg_i + 1 < len(dirs):
                    un = dirs[seg_i + 1]
                    min_cos = min(min_cos, u[0] * un[0] + u[1] * un[1])
                if min_cos < 0.80:
                    sub_step = 3.0
                elif min_cos < 0.99:
                    sub_step = 4.5
                else:
                    sub_step = 10.0
                sub = max(1, int(math.ceil(dist / sub_step)))
                for i in range(1, sub + 1):
                    t = i / sub
                    px = max(0, min(ABS_X_MAX, int(round(prev.x + dx * t))))
                    py = max(0, min(ABS_Y_MAX, int(round(prev.y + dy * t))))
                    if px != dense_c[-1].x or py != dense_c[-1].y or i == sub:
                        dense_c.append(
                            Point(
                                x=px,
                                y=py,
                                pressure=nxt.pressure,
                                tilt_x=nxt.tilt_x,
                                tilt_y=nxt.tilt_y,
                            )
                        )
            if len(dense_c) >= 2:
                # 1-sample zero-velocity start/end anchor prevents start clipping and end overshoot.
                dense_c = [dense_c[0], *dense_c, dense_c[-1]]
            out.append(dense_c)
            continue

        dense: list[Point] = [raw_verts[0]]
        for prev, nxt in zip(raw_verts, raw_verts[1:]):
            dx = nxt.x - prev.x
            dy = nxt.y - prev.y
            dist = math.hypot(dx, dy)
            if dist < 1.0:
                continue

            if precision_mode:
                steps = 5
                scale = 1.0 if dist <= 550.0 else 1.045
                eff_dx, eff_dy = dx * scale, dy * scale
            else:
                steps = max(2, int(math.ceil(dist / resample_raw_step)))
                eff_dx, eff_dy = dx, dy

            for i in range(1, steps + 1):
                t = i / steps
                px = max(0, min(ABS_X_MAX, int(round(prev.x + eff_dx * t))))
                py = max(0, min(ABS_Y_MAX, int(round(prev.y + eff_dy * t))))
                if px != dense[-1].x or py != dense[-1].y or i == steps:
                    dense.append(
                        Point(
                            x=px,
                            y=py,
                            pressure=nxt.pressure,
                            tilt_x=nxt.tilt_x,
                            tilt_y=nxt.tilt_y,
                        )
                    )

        if len(dense) == 1:
            p = dense[0]
            dense.append(Point(x=min(ABS_X_MAX, p.x + 1), y=p.y, pressure=p.pressure))
        if precision_mode and len(dense) >= 2:
            dense = [dense[0], *dense, dense[-1]]
        out.append(dense)
    return out


def decode_rle_gray(rle: bytes, *, expected_len: int | None = None) -> bytes:
    if len(rle) % 2 != 0:
        raise ValueError("Odd RLE byte length")
    out = bytearray()
    for i in range(0, len(rle), 2):
        count = rle[i]
        val = rle[i + 1]
        if count == 0:
            raise ValueError("Zero RLE run count")
        if expected_len is not None and len(out) + count > expected_len:
            raise ValueError(
                f"RLE payload exceeds expected size ({len(out) + count} > {expected_len})"
            )
        out.extend(bytes([val]) * count)
    if expected_len is not None and len(out) != expected_len:
        raise ValueError(f"RLE decoded length {len(out)} != expected {expected_len}")
    return bytes(out)


def encode_draw_strokes(
    seq: int,
    strokes: Sequence[Sequence[Point]],
    *,
    tool: DrawTool = DrawTool.PEN,
    delay_us: int = 4000,
) -> bytes:
    if not strokes or len(strokes) > MAX_STROKES:
        raise ValueError(f"stroke_count must be 1..={MAX_STROKES}, got {len(strokes)}")
    total_points = sum(len(s) for s in strokes)
    if total_points == 0 or total_points > MAX_POINTS:
        raise ValueError(f"total points must be 1..={MAX_POINTS}, got {total_points}")

    clamped_delay = max(0, min(0xFFFF, int(delay_us)))
    buf = bytearray()
    buf.extend(struct.pack("<BHH", int(tool), clamped_delay, len(strokes)))
    for stroke in strokes:
        if not stroke:
            raise ValueError("Empty stroke in DRAW_STROKES batch")
        buf.extend(struct.pack("<H", len(stroke)))
        for pt in stroke:
            buf.extend(
                POINT_STRUCT.pack(
                    max(0, min(ABS_X_MAX, int(pt.x))),
                    max(0, min(ABS_Y_MAX, int(pt.y))),
                    max(0, min(ABS_PRESSURE_MAX, int(pt.pressure))),
                    max(-9000, min(9000, int(pt.tilt_x))),
                    max(-9000, min(9000, int(pt.tilt_y))),
                )
            )
    return encode_frame(MSG_DRAW_STROKES, seq, bytes(buf))


def split_strokes_into_batches(
    strokes: Iterable[Sequence[Point]],
    *,
    max_strokes: int = MAX_STROKES,
    max_points: int = MAX_POINTS,
) -> list[list[list[Point]]]:
    """Splits arbitrary strokes into protocol-legal `DRAW_STROKES` batches."""
    if max_strokes < 1 or max_points < 2:
        raise ValueError(
            f"max_strokes must be >= 1 and max_points >= 2 (got {max_strokes}, {max_points})"
        )
    batches: list[list[list[Point]]] = []
    cur_batch: list[list[Point]] = []
    cur_pts = 0

    for raw_stroke in strokes:
        pts = list(raw_stroke)
        if not pts:
            continue
        # If a single stroke exceeds max_points, split it with a 1-point overlap.
        idx = 0
        while idx < len(pts):
            chunk = pts[idx : idx + max_points]
            idx += max_points - 1 if (idx + max_points) < len(pts) else max_points
            if cur_batch and (
                len(cur_batch) >= max_strokes or cur_pts + len(chunk) > max_points
            ):
                batches.append(cur_batch)
                cur_batch = []
                cur_pts = 0
            cur_batch.append(chunk)
            cur_pts += len(chunk)

    if cur_batch:
        batches.append(cur_batch)
    return batches


def decode_header(data: bytes) -> tuple[int, int, int]:
    if len(data) != HEADER_SIZE:
        raise ValueError(f"Expected {HEADER_SIZE} header bytes, got {len(data)}")
    return HEADER_STRUCT.unpack(data)


def decode_device_message(msg_type: int, seq: int, payload: bytes) -> DeviceEvent:
    if msg_type == MSG_READY and len(payload) == 2:
        return ReadyEvent(
            proto_version=payload[0],
            allow_write=bool(payload[1] & READY_FLAG_ALLOW_WRITE),
            allow_screen=bool(payload[1] & READY_FLAG_ALLOW_SCREEN),
        )
    if msg_type == MSG_SCREEN_FRAME and len(payload) >= 5:
        width, height, fmt = struct.unpack_from("<HHB", payload, 0)
        expected_len = width * height
        if expected_len <= 0 or expected_len > 4_000_000:
            raise ValueError(f"Invalid screen dimensions: {width}x{height}")
        if fmt == SCREEN_FMT_GRAY8_RLE:
            return ScreenFrameEvent(
                seq=seq,
                width=width,
                height=height,
                gray_pixels=decode_rle_gray(payload[5:], expected_len=expected_len),
                format=fmt,
            )
        if fmt == SCREEN_FMT_RGB332_RLE:
            raw_rgb332 = decode_rle_gray(payload[5:], expected_len=expected_len)
            return ScreenFrameEvent(
                seq=seq,
                width=width,
                height=height,
                gray_pixels=rgb332_to_gray(raw_rgb332),
                format=fmt,
                rgb332_pixels=raw_rgb332,
            )
    if msg_type == MSG_PEN_STATE and len(payload) == 1:
        return PenStateEvent(state=PenStateKind(payload[0]))
    if msg_type == MSG_ACK and len(payload) == 1:
        return AckEvent(seq=seq, status=AckStatus(payload[0]))
    if msg_type == MSG_PONG and len(payload) == 0:
        return PongEvent(seq=seq)
    if msg_type == MSG_DEVICE_ERROR and len(payload) == 1:
        return DeviceErrorEvent(code=DeviceErrorCode(payload[0]))
    if msg_type == MSG_UI_STATE and len(payload) == 16:
        status_kind, has_state, flags, dock_id, tool_id, p1_id, p2_id, brushes, x0, y0, x1, y1 = (
            struct.unpack("<BBBBBBBBHHHH", payload)
        )
        status_map = {0: "unknown", 1: "stale", 2: "verified"}
        dock_map = {0: "none", 1: "right", 2: "bottom"}
        tool_map = {
            0: "unknown",
            1: "pen1",
            2: "pen2",
            3: "text",
            4: "eraser",
            5: "selection",
            6: "layers",
        }
        color_map: dict[int, str | None] = {
            0: None,
            1: "black",
            2: "gray",
            3: "white",
            4: "yellow",
            5: "red",
            6: "green",
            7: "blue",
            8: "magenta",
            9: "cyan",
            10: "other",
        }
        brush_map: dict[int, str | None] = {
            0: None,
            1: "ballpoint",
            2: "fineliner",
            3: "highlighter",
            4: "marker",
            5: "pencil",
            6: "mechanical_pencil",
            7: "paintbrush",
            8: "calligraphy",
            9: "shader",
        }
        return UiStateEvent(
            status=status_map.get(status_kind, "unknown"),
            notebook_open=(has_state == 2),
            toolbar_open=bool(flags & 0x01),
            toolbar_dock=dock_map.get(dock_id, "none"),
            zoomed=bool(flags & 0x02),
            drawer_open=bool(flags & 0x04),
            can_draw=bool(flags & 0x08),
            active_tool=tool_map.get(tool_id, "unknown"),
            pen1_color=color_map.get(p1_id),
            pen2_color=color_map.get(p2_id),
            writable_rect=(x0, y0, x1, y1),
            pen1_brush=brush_map.get(brushes & 0x0F),
            pen2_brush=brush_map.get((brushes >> 4) & 0x0F),
        )
    if msg_type == MSG_RM_FILE and len(payload) >= 2:
        (path_len,) = struct.unpack_from("<H", payload, 0)
        if 2 + path_len <= len(payload):
            rel_path = payload[2 : 2 + path_len].decode("utf-8", errors="replace")
            data = payload[2 + path_len :]
            return RmFileEvent(rel_path=rel_path, data=data)
    raise ValueError(f"Malformed device message type=0x{msg_type:02x} len={len(payload)}")
