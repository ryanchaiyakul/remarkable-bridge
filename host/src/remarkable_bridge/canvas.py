"""Composable `Canvas`, geometric primitives, SVG/ASCII vectorizers, and layout helpers.

All coordinates use canonical `810x1080` screen pixels.
"""

from __future__ import annotations

import math
import re
import xml.etree.ElementTree as ET
from typing import Iterable, Iterator, Sequence

from remarkable_bridge.protocol import Point, ScreenFrameEvent

Stroke = list[Point]
Strokes = list[Stroke]

# Verified Paper Pro toolbar slot centers (56px uniform pitch) in 810x1080 space.
RIGHT_TOOLBAR_SLOTS: dict[str, tuple[int, int]] = {
    "pen1": (56, 112),
    "pen2": (112, 168),
    "text": (168, 224),
    "eraser": (224, 280),
    "selection": (280, 336),
    "layers": (336, 392),
    "undo": (392, 448),
    "redo": (448, 504),
}
RIGHT_TOOLBAR_CENTER_X = 783

BOTTOM_TOOLBAR_SLOTS: dict[str, tuple[int, int]] = {
    "pen1": (58, 114),
    "pen2": (114, 170),
    "text": (170, 226),
    "eraser": (226, 282),
    "selection": (282, 338),
    "layers": (338, 394),
    "undo": (394, 450),
    "redo": (450, 506),
}
BOTTOM_TOOLBAR_CENTER_Y = 1052


def toolbar_slot_center(tool: str, dock: str = "right") -> tuple[int, int]:
    """Returns canonical `810x1080` tap center `(x, y)` for a toolbar button."""
    if tool not in RIGHT_TOOLBAR_SLOTS:
        raise ValueError(
            f"Unknown toolbar slot {tool!r}; expected one of {list(RIGHT_TOOLBAR_SLOTS)}"
        )
    if dock == "bottom":
        x0, x1 = BOTTOM_TOOLBAR_SLOTS[tool]
        return ((x0 + x1) // 2, BOTTOM_TOOLBAR_CENTER_Y)
    y0, y1 = RIGHT_TOOLBAR_SLOTS[tool]
    return (RIGHT_TOOLBAR_CENTER_X, (y0 + y1) // 2)


def find_empty_rect(
    frame: ScreenFrameEvent,
    *,
    writable_rect: tuple[int, int, int, int] | None = None,
    min_height_px: int = 80,
    margin_px: int = 24,
) -> tuple[int, int, int, int] | None:
    """Finds the first empty band inside `writable_rect` (safe on lined & grid templates).

    Uses luma `< 160` plus 4-neighbor connectivity so 1 px template rules (luma ~180)
    and isolated 1x1 grid intersections (luma ~106) are never mistaken for ink.
    """
    w, h, gray = frame.width, frame.height, frame.gray_pixels
    x0, y0, x1, y1 = writable_rect or (20, 56, w - 62, h - 20)
    x0 = max(1, x0 + margin_px)
    x1 = min(w - 1, x1 - margin_px)
    y0 = max(1, y0 + margin_px)
    y1 = min(h - 1, y1 - margin_px)
    if x1 <= x0 or y1 <= y0:
        return None

    def _scan(rx0: int, rx1: int) -> tuple[int, int, int, int] | None:
        run_start: int | None = None
        for y in range(y0, y1):
            row_off = y * w
            ink = 0
            for x in range(rx0, rx1):
                idx = row_off + x
                if gray[idx] < 160 and (
                    gray[idx - 1] < 160
                    or gray[idx + 1] < 160
                    or gray[idx - w] < 160
                    or gray[idx + w] < 160
                ):
                    ink += 1
                    if ink > 4:
                        break
            if ink <= 4:
                if run_start is None:
                    run_start = y
            else:
                if run_start is not None and (y - run_start) >= min_height_px:
                    return (rx0, run_start, rx1, y - 1)
                run_start = None
        if run_start is not None and (y1 - run_start) >= min_height_px:
            return (rx0, run_start, rx1, y1 - 1)
        return None

    full = _scan(x0, x1)
    if full is not None:
        return full
    mid = (x0 + x1) // 2
    return _scan(x0, mid) or _scan(mid, x1)


def sample_quad(
    p0: tuple[float, float],
    p1: tuple[float, float],
    p2: tuple[float, float],
    steps: int = 10,
) -> list[tuple[float, float]]:
    out: list[tuple[float, float]] = []
    for i in range(1, steps + 1):
        t = i / steps
        mt = 1.0 - t
        out.append(
            (
                mt * mt * p0[0] + 2.0 * mt * t * p1[0] + t * t * p2[0],
                mt * mt * p0[1] + 2.0 * mt * t * p1[1] + t * t * p2[1],
            )
        )
    return out


def sample_cubic(
    p0: tuple[float, float],
    p1: tuple[float, float],
    p2: tuple[float, float],
    p3: tuple[float, float],
    steps: int = 14,
) -> list[tuple[float, float]]:
    out: list[tuple[float, float]] = []
    for i in range(1, steps + 1):
        t = i / steps
        mt = 1.0 - t
        out.append(
            (
                mt**3 * p0[0] + 3 * mt**2 * t * p1[0] + 3 * mt * t**2 * p2[0] + t**3 * p3[0],
                mt**3 * p0[1] + 3 * mt**2 * t * p1[1] + 3 * mt * t**2 * p2[1] + t**3 * p3[1],
            )
        )
    return out


def trapezoid_ease(u: float, ramp: float = 0.08) -> float:
    """Constant-speed parameterization with short ease-in/out at `[0, ramp]` and `[1-ramp, 1]`."""
    norm = 1.0 - ramp
    if u <= ramp:
        return (0.5 * u * u / ramp) / norm
    if u >= 1.0 - ramp:
        d = 1.0 - u
        return 1.0 - (0.5 * d * d / ramp) / norm
    return (u - 0.5 * ramp) / norm


def rect_to_strokes(
    x0: float, y0: float, x1: float, y1: float, *, pressure: int = 4095
) -> Strokes:
    """Crisp axis-aligned rectangle as 4 separate strokes (zero corner rounding)."""
    return [
        [Point(x0, y0, pressure), Point(x1, y0, pressure)],
        [Point(x1, y0, pressure), Point(x1, y1, pressure)],
        [Point(x1, y1, pressure), Point(x0, y1, pressure)],
        [Point(x0, y1, pressure), Point(x0, y0, pressure)],
    ]


def arrow_to_strokes(
    x0: float,
    y0: float,
    x1: float,
    y1: float,
    *,
    head_len: float = 12.0,
    pressure: int = 4095,
) -> Strokes:
    """Line with an open arrowhead pointing to `(x1, y1)`."""
    angle = math.atan2(y1 - y0, x1 - x0)
    a1 = angle + math.pi * 0.8
    a2 = angle - math.pi * 0.8
    hx1, hy1 = x1 + head_len * math.cos(a1), y1 + head_len * math.sin(a1)
    hx2, hy2 = x1 + head_len * math.cos(a2), y1 + head_len * math.sin(a2)
    return [
        [Point(x0, y0, pressure), Point(x1, y1, pressure)],
        [Point(hx1, hy1, pressure), Point(x1, y1, pressure)],
        [Point(hx2, hy2, pressure), Point(x1, y1, pressure)],
    ]


def circle_to_strokes(
    cx: float,
    cy: float,
    radius: float,
    *,
    segments: int = 140,
    pressure: int = 4095,
) -> Strokes:
    """Smooth closed circle centered at `(cx, cy)`."""
    pts = [
        Point(
            cx + radius * math.cos(2.0 * math.pi * trapezoid_ease(i / segments)),
            cy + radius * math.sin(2.0 * math.pi * trapezoid_ease(i / segments)),
            pressure,
        )
        for i in range(segments + 1)
    ]
    return [pts]


def ascii_box_to_strokes(
    diagram: str,
    *,
    x: float,
    y: float,
    cell_w: float = 18.0,
    cell_h: float = 24.0,
    pressure: int = 4095,
) -> Strokes:
    """Vectorizes an ASCII/Unicode box diagram into crisp line segments + Hershey labels."""
    from remarkable_bridge.text import text_to_strokes

    lines = diagram.splitlines()
    strokes: Strokes = []
    h_chars = {"-", "─", "═"}
    v_chars = {"|", "│", "║"}
    corner_chars = {"+", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼"}

    for row_idx, line in enumerate(lines):
        cy = y + (row_idx + 0.5) * cell_h
        col = 0
        while col < len(line):
            ch = line[col]
            if ch in h_chars or (
                ch in corner_chars and col + 1 < len(line) and line[col + 1] in h_chars
            ):
                start = col
                while col < len(line) and (line[col] in h_chars or line[col] in corner_chars):
                    col += 1
                end = col - 1
                if end > start or line[start] in h_chars:
                    x0 = x + (start + (0.5 if line[start] in corner_chars else 0.0)) * cell_w
                    x1 = x + (end + (0.5 if line[end] in corner_chars else 1.0)) * cell_w
                    strokes.append([Point(x0, cy, pressure), Point(x1, cy, pressure)])
            else:
                col += 1

    max_cols = max((len(l) for l in lines), default=0)
    for col in range(max_cols):
        cx = x + (col + 0.5) * cell_w
        row = 0
        while row < len(lines):
            ch = lines[row][col] if col < len(lines[row]) else " "
            next_ch = (
                lines[row + 1][col]
                if row + 1 < len(lines) and col < len(lines[row + 1])
                else " "
            )
            if ch in v_chars or (ch in corner_chars and next_ch in v_chars):
                start = row
                while row < len(lines):
                    cur = lines[row][col] if col < len(lines[row]) else " "
                    if cur in v_chars or cur in corner_chars:
                        row += 1
                    else:
                        break
                end = row - 1
                if end > start or ch in v_chars:
                    y0 = y + (start + (0.5 if lines[start][col] in corner_chars else 0.0)) * cell_h
                    y1 = y + (end + (0.5 if lines[end][col] in corner_chars else 1.0)) * cell_h
                    strokes.append([Point(cx, y0, pressure), Point(cx, y1, pressure)])
            else:
                row += 1

    # Render non-box character runs centered inside their cell span with Hershey sans.
    font_size = min(cell_w * 1.15, cell_h * 0.72)
    for row_idx, line in enumerate(lines):
        col = 0
        while col < len(line):
            ch = line[col]
            if ch == " " or ch in h_chars or ch in v_chars or ch in corner_chars:
                col += 1
                continue
            start = col
            while col < len(line) and line[col] not in h_chars and line[col] not in v_chars and line[col] not in corner_chars:
                col += 1
            run = line[start:col].rstrip(" ")
            if run:
                run_strokes = text_to_strokes(run, x=0.0, y=0.0, size=font_size, font="sans", pressure=pressure)
                bb = strokes_bbox(run_strokes)
                span_x0 = x + start * cell_w
                span_w = len(run) * cell_w
                if bb is not None:
                    rw = bb[2] - bb[0]
                    dx = span_x0 + (span_w - rw) * 0.5 - bb[0]
                    dy = y + row_idx * cell_h + (cell_h - (bb[3] - bb[1])) * 0.5 - bb[1]
                    strokes.extend(
                        [[Point(p.x + dx, p.y + dy, p.pressure) for p in s] for s in run_strokes]
                    )

    return strokes


_TOKEN_RE = re.compile(
    r"[MmLlHhVvCcSsQqTtAaZz]|[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?"
)

_NON_VISUAL_SVG_TAGS = frozenset(
    {"defs", "clippath", "mask", "symbol", "marker", "pattern", "style", "title", "desc"}
)


def _strip_ns(tag: str) -> str:
    return tag.rsplit("}", 1)[-1].lower()


def _parse_num(val: str | None, default: float = 0.0) -> float:
    if not val:
        return default
    m = re.match(r"\s*([-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?)", val)
    return float(m.group(1)) if m else default


def _sample_svg_arc(
    p0: tuple[float, float],
    rx: float,
    ry: float,
    x_rot_deg: float,
    large_arc: bool,
    sweep: bool,
    p1: tuple[float, float],
    steps: int = 20,
) -> list[tuple[float, float]]:
    """Samples an SVG elliptical arc from `p0` to `p1` (W3C F.6.5 parameterization)."""
    x1, y1 = p0
    x2, y2 = p1
    if math.hypot(x2 - x1, y2 - y1) < 1e-9:
        return []
    rx, ry = abs(rx), abs(ry)
    if rx < 1e-9 or ry < 1e-9:
        return [p1]

    phi = math.radians(x_rot_deg % 360.0)
    cos_p, sin_p = math.cos(phi), math.sin(phi)
    dx2, dy2 = (x1 - x2) * 0.5, (y1 - y2) * 0.5
    x1p = cos_p * dx2 + sin_p * dy2
    y1p = -sin_p * dx2 + cos_p * dy2

    lam = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry)
    if lam > 1.0:
        s = math.sqrt(lam)
        rx *= s
        ry *= s

    num = max(0.0, rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p)
    den = rx * rx * y1p * y1p + ry * ry * x1p * x1p
    coef = math.sqrt(num / den) if den > 1e-12 else 0.0
    if large_arc == sweep:
        coef = -coef
    cxp = coef * (rx * y1p) / ry
    cyp = coef * -(ry * x1p) / rx

    cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5
    cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5

    def _angle(ux: float, uy: float, vx: float, vy: float) -> float:
        dot = ux * vx + uy * vy
        mag = max(1e-12, math.hypot(ux, uy) * math.hypot(vx, vy))
        ang = math.acos(max(-1.0, min(1.0, dot / mag)))
        return -ang if (ux * vy - uy * vx) < 0 else ang

    theta1 = _angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry)
    dtheta = _angle(
        (x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry
    )
    if not sweep and dtheta > 0:
        dtheta -= 2.0 * math.pi
    elif sweep and dtheta < 0:
        dtheta += 2.0 * math.pi

    out: list[tuple[float, float]] = []
    for i in range(1, steps + 1):
        t = theta1 + dtheta * (i / steps)
        ct, st = math.cos(t), math.sin(t)
        px = cx + cos_p * (rx * ct) - sin_p * (ry * st)
        py = cy + sin_p * (rx * ct) + cos_p * (ry * st)
        out.append((px, py))
    return out


def _parse_path_d(d: str) -> list[list[tuple[float, float]]]:
    tokens = _TOKEN_RE.findall(d)
    idx = 0
    cmd = ""
    prev_cmd = ""
    cx, cy = 0.0, 0.0
    sx, sy = 0.0, 0.0
    last_ctrl: tuple[float, float] | None = None
    strokes: list[list[tuple[float, float]]] = []
    cur: list[tuple[float, float]] = []

    def _next_f() -> float:
        nonlocal idx
        if idx >= len(tokens) or tokens[idx].isalpha():
            raise ValueError(f"Malformed SVG path data near token index {idx}")
        val = float(tokens[idx])
        idx += 1
        return val

    def _has_num() -> bool:
        return idx < len(tokens) and not tokens[idx].isalpha()

    while idx < len(tokens):
        if tokens[idx].isalpha():
            cmd = tokens[idx]
            idx += 1
        if cmd in ("M", "m"):
            if len(cur) >= 2:
                strokes.append(cur)
            x, y = _next_f(), _next_f()
            if cmd == "m":
                x, y = cx + x, cy + y
            cx, cy = x, y
            sx, sy = x, y
            cur = [(cx, cy)]
            last_ctrl = None
            prev_cmd = cmd
            cmd = "L" if cmd == "M" else "l"
        elif cmd in ("L", "l"):
            while _has_num():
                x, y = _next_f(), _next_f()
                if cmd == "l":
                    x, y = cx + x, cy + y
                cx, cy = x, y
                cur.append((cx, cy))
                last_ctrl = None
                prev_cmd = cmd
        elif cmd in ("H", "h"):
            while _has_num():
                x = _next_f()
                cx = cx + x if cmd == "h" else x
                cur.append((cx, cy))
                last_ctrl = None
                prev_cmd = cmd
        elif cmd in ("V", "v"):
            while _has_num():
                y = _next_f()
                cy = cy + y if cmd == "v" else y
                cur.append((cx, cy))
                last_ctrl = None
                prev_cmd = cmd
        elif cmd in ("C", "c"):
            while _has_num():
                x1, y1, x2, y2, x, y = (_next_f() for _ in range(6))
                if cmd == "c":
                    x1, y1 = cx + x1, cy + y1
                    x2, y2 = cx + x2, cy + y2
                    x, y = cx + x, cy + y
                cur.extend(sample_cubic((cx, cy), (x1, y1), (x2, y2), (x, y), steps=18))
                last_ctrl = (x2, y2)
                cx, cy = x, y
                prev_cmd = cmd
        elif cmd in ("S", "s"):
            while _has_num():
                x2, y2, x, y = (_next_f() for _ in range(4))
                if cmd == "s":
                    x2, y2 = cx + x2, cy + y2
                    x, y = cx + x, cy + y
                if last_ctrl is not None and prev_cmd in ("C", "c", "S", "s"):
                    x1, y1 = 2 * cx - last_ctrl[0], 2 * cy - last_ctrl[1]
                else:
                    x1, y1 = cx, cy
                cur.extend(sample_cubic((cx, cy), (x1, y1), (x2, y2), (x, y), steps=18))
                last_ctrl = (x2, y2)
                cx, cy = x, y
                prev_cmd = cmd
        elif cmd in ("Q", "q"):
            while _has_num():
                x1, y1, x, y = (_next_f() for _ in range(4))
                if cmd == "q":
                    x1, y1 = cx + x1, cy + y1
                    x, y = cx + x, cy + y
                cur.extend(sample_quad((cx, cy), (x1, y1), (x, y), steps=14))
                last_ctrl = (x1, y1)
                cx, cy = x, y
                prev_cmd = cmd
        elif cmd in ("T", "t"):
            while _has_num():
                x, y = _next_f(), _next_f()
                if cmd == "t":
                    x, y = cx + x, cy + y
                if last_ctrl is not None and prev_cmd in ("Q", "q", "T", "t"):
                    x1, y1 = 2 * cx - last_ctrl[0], 2 * cy - last_ctrl[1]
                else:
                    x1, y1 = cx, cy
                cur.extend(sample_quad((cx, cy), (x1, y1), (x, y), steps=14))
                last_ctrl = (x1, y1)
                cx, cy = x, y
                prev_cmd = cmd
        elif cmd in ("A", "a"):
            while _has_num():
                rx, ry, rot, laf, swf, x, y = (_next_f() for _ in range(7))
                if cmd == "a":
                    x, y = cx + x, cy + y
                cur.extend(
                    _sample_svg_arc((cx, cy), rx, ry, rot, bool(int(laf)), bool(int(swf)), (x, y))
                )
                cx, cy = x, y
                last_ctrl = None
                prev_cmd = cmd
        elif cmd in ("Z", "z"):
            if cur and (cx != sx or cy != sy):
                cur.append((sx, sy))
            if len(cur) >= 2:
                strokes.append(cur)
            cur = []
            cx, cy = sx, sy
            last_ctrl = None
            prev_cmd = cmd
        else:
            break

    if len(cur) >= 2:
        strokes.append(cur)
    return strokes


def _parse_points_attr(raw: str) -> list[tuple[float, float]]:
    nums = [float(m) for m in re.findall(r"[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?", raw)]
    return [(nums[i], nums[i + 1]) for i in range(0, len(nums) - 1, 2)]


def svg_to_strokes(
    svg_xml: str,
    *,
    x: float,
    y: float,
    width: float,
    height: float | None = None,
    pressure: int = 4095,
) -> Strokes:
    """Converts an SVG string into `810x1080` screen-pixel strokes fitted into `(x, y, width, height)`."""
    try:
        root = ET.fromstring(svg_xml)
    except ET.ParseError as exc:
        raise ValueError(f"Malformed SVG XML: {exc}") from exc

    raw_strokes: list[list[tuple[float, float]]] = []

    def _walk(el: ET.Element) -> None:
        tag = _strip_ns(el.tag)
        if tag in _NON_VISUAL_SVG_TAGS:
            return
        if tag == "path":
            raw_strokes.extend(_parse_path_d(el.attrib.get("d", "")))
        elif tag == "line":
            raw_strokes.append(
                [
                    (_parse_num(el.attrib.get("x1")), _parse_num(el.attrib.get("y1"))),
                    (_parse_num(el.attrib.get("x2")), _parse_num(el.attrib.get("y2"))),
                ]
            )
        elif tag == "rect":
            rx, ry = _parse_num(el.attrib.get("x")), _parse_num(el.attrib.get("y"))
            rw, rh = _parse_num(el.attrib.get("width")), _parse_num(el.attrib.get("height"))
            if rw > 0 and rh > 0:
                raw_strokes.extend(
                    [
                        [(rx, ry), (rx + rw, ry)],
                        [(rx + rw, ry), (rx + rw, ry + rh)],
                        [(rx + rw, ry + rh), (rx, ry + rh)],
                        [(rx, ry + rh), (rx, ry)],
                    ]
                )
        elif tag in ("circle", "ellipse"):
            cx, cy = _parse_num(el.attrib.get("cx")), _parse_num(el.attrib.get("cy"))
            rx = _parse_num(el.attrib.get("r" if tag == "circle" else "rx"))
            ry = rx if tag == "circle" else _parse_num(el.attrib.get("ry"))
            if rx > 0 and ry > 0:
                segs = 140
                raw_strokes.append(
                    [
                        (
                            cx + rx * math.cos(2.0 * math.pi * trapezoid_ease(i / segs)),
                            cy + ry * math.sin(2.0 * math.pi * trapezoid_ease(i / segs)),
                        )
                        for i in range(segs + 1)
                    ]
                )
        elif tag in ("polyline", "polygon"):
            pts = _parse_points_attr(el.attrib.get("points", ""))
            if len(pts) >= 2:
                if tag == "polygon":
                    for p0, p1 in zip(pts, pts[1:] + [pts[0]]):
                        raw_strokes.append([p0, p1])
                else:
                    raw_strokes.append(pts)
        for child in el:
            _walk(child)

    _walk(root)

    if not raw_strokes:
        return []

    vb = root.attrib.get("viewBox")
    if vb:
        nums = [
            float(v)
            for v in re.findall(r"[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?", vb)
        ]
        if len(nums) < 4 or nums[2] <= 0.0 or nums[3] <= 0.0:
            raise ValueError(f"Invalid SVG viewBox: {vb!r}")
        vx, vy, vw, vh = nums[0], nums[1], nums[2], nums[3]
    else:
        xs = [p[0] for s in raw_strokes for p in s]
        ys = [p[1] for s in raw_strokes for p in s]
        vx, vy = min(xs), min(ys)
        vw = max(1e-6, max(xs) - vx)
        vh = max(1e-6, max(ys) - vy)

    scale = width / vw if height is None else min(width / vw, height / vh)
    return [
        [Point(x + (px - vx) * scale, y + (py - vy) * scale, pressure) for px, py in s]
        for s in raw_strokes
    ]


def strokes_bbox(strokes: Iterable[Sequence[Point]]) -> tuple[float, float, float, float] | None:
    """Returns `(x0, y0, x1, y1)` bounding box of `strokes`, or `None` if empty."""
    min_x = min_y = float("inf")
    max_x = max_y = float("-inf")
    found = False
    for s in strokes:
        for p in s:
            found = True
            if p.x < min_x:
                min_x = p.x
            if p.y < min_y:
                min_y = p.y
            if p.x > max_x:
                max_x = p.x
            if p.y > max_y:
                max_y = p.y
    return (min_x, min_y, max_x, max_y) if found else None


class Canvas:
    """Composable vector stroke builder in canonical `810x1080` screen pixels."""

    def __init__(self, strokes: Iterable[Sequence[Point]] = ()) -> None:
        self.strokes: Strokes = [list(s) for s in strokes if s]

    def __iter__(self) -> Iterator[Stroke]:
        return iter(self.strokes)

    def __len__(self) -> int:
        return len(self.strokes)

    def add(self, strokes: Iterable[Sequence[Point]]) -> Canvas:
        self.strokes.extend(list(s) for s in strokes if s)
        return self

    def line(
        self, x0: float, y0: float, x1: float, y1: float, *, pressure: int = 4095
    ) -> Canvas:
        self.strokes.append([Point(x0, y0, pressure), Point(x1, y1, pressure)])
        return self

    def polyline(self, points: Sequence[tuple[float, float]], *, pressure: int = 4095) -> Canvas:
        if len(points) >= 2:
            self.strokes.append([Point(px, py, pressure) for px, py in points])
        return self

    def rect(
        self, x0: float, y0: float, x1: float, y1: float, *, pressure: int = 4095
    ) -> Canvas:
        return self.add(rect_to_strokes(x0, y0, x1, y1, pressure=pressure))

    def circle(
        self, cx: float, cy: float, radius: float, *, segments: int = 140, pressure: int = 4095
    ) -> Canvas:
        return self.add(circle_to_strokes(cx, cy, radius, segments=segments, pressure=pressure))

    def arrow(
        self,
        x0: float,
        y0: float,
        x1: float,
        y1: float,
        *,
        head_len: float = 12.0,
        pressure: int = 4095,
    ) -> Canvas:
        return self.add(arrow_to_strokes(x0, y0, x1, y1, head_len=head_len, pressure=pressure))

    def text(
        self,
        text: str,
        *,
        x: float = 0.0,
        y: float = 0.0,
        size: float = 32.0,
        font: str | None = None,
        max_width: float | None = None,
        pressure: int = 4095,
    ) -> Canvas:
        from remarkable_bridge.text import text_to_strokes

        return self.add(
            text_to_strokes(
                text,
                x=x,
                y=y,
                size=size,
                font=font,
                max_width=max_width,
                pressure=pressure,
            )
        )

    def ascii_box(
        self,
        diagram: str,
        *,
        x: float = 0.0,
        y: float = 0.0,
        cell_w: float = 18.0,
        cell_h: float = 24.0,
        pressure: int = 4095,
    ) -> Canvas:
        return self.add(
            ascii_box_to_strokes(diagram, x=x, y=y, cell_w=cell_w, cell_h=cell_h, pressure=pressure)
        )

    def svg(
        self,
        svg_xml: str,
        *,
        x: float = 0.0,
        y: float = 0.0,
        width: float = 200.0,
        height: float | None = None,
        pressure: int = 4095,
    ) -> Canvas:
        return self.add(
            svg_to_strokes(svg_xml, x=x, y=y, width=width, height=height, pressure=pressure)
        )

    def bbox(self) -> tuple[float, float, float, float] | None:
        return strokes_bbox(self.strokes)

    def translate(self, dx: float, dy: float) -> Canvas:
        self.strokes = [
            [Point(p.x + dx, p.y + dy, p.pressure, p.tilt_x, p.tilt_y) for p in s]
            for s in self.strokes
        ]
        return self

    def scale(
        self, sx: float, sy: float | None = None, *, origin: tuple[float, float] = (0.0, 0.0)
    ) -> Canvas:
        esy = sx if sy is None else sy
        ox, oy = origin
        self.strokes = [
            [
                Point(ox + (p.x - ox) * sx, oy + (p.y - oy) * esy, p.pressure, p.tilt_x, p.tilt_y)
                for p in s
            ]
            for s in self.strokes
        ]
        return self

    def fit(self, rect: tuple[float, float, float, float], *, padding: float = 0.0) -> Canvas:
        """Uniformly scales (if needed) and translates strokes to fit inside `rect`."""
        bb = self.bbox()
        if bb is None:
            return self
        bx0, by0, bx1, by1 = bb
        bw, bh = max(1e-6, bx1 - bx0), max(1e-6, by1 - by0)
        rx0, ry0, rx1, ry1 = rect[0] + padding, rect[1] + padding, rect[2] - padding, rect[3] - padding
        rw, rh = max(1.0, rx1 - rx0), max(1.0, ry1 - ry0)
        s = min(1.0, rw / bw, rh / bh)
        self.strokes = [
            [
                Point(rx0 + (p.x - bx0) * s, ry0 + (p.y - by0) * s, p.pressure, p.tilt_x, p.tilt_y)
                for p in st
            ]
            for st in self.strokes
        ]
        return self
