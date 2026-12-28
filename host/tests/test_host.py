"""Unit and mock-transport integration tests for `remarkable_bridge`."""

from __future__ import annotations

import queue
import struct
import zlib
from pathlib import Path

import pytest

from remarkable_bridge import (
    AckStatus,
    Bridge,
    BridgeConfig,
    BridgeError,
    Canvas,
    DrawTool,
    PenStateEvent,
    PenStateKind,
    Point,
    RmFileEvent,
    SCREEN_HEIGHT,
    SCREEN_WIDTH,
    ScreenFrameEvent,
    UiStateEvent,
    find_empty_rect,
)
from remarkable_bridge.bridge import build_deploy_command
from remarkable_bridge.canvas import (
    arrow_to_strokes,
    ascii_box_to_strokes,
    circle_to_strokes,
    rect_to_strokes,
    svg_to_strokes,
    toolbar_slot_center,
)
from remarkable_bridge.protocol import (
    HEADER_SIZE,
    MAGIC,
    MSG_ABORT,
    MSG_ACK,
    MSG_DRAW_STROKES,
    MSG_PEN_STATE,
    MSG_PING,
    MSG_PONG,
    MSG_READY,
    MSG_RM_FILE,
    MSG_UI_STATE,
    PROTO_VERSION,
    READY_FLAG_ALLOW_SCREEN,
    READY_FLAG_ALLOW_WRITE,
    decode_header,
    encode_draw_strokes,
    encode_frame,
    encode_png,
    rgb332_to_rgb_tuple,
    screen_to_stylus,
    split_strokes_into_batches,
    strokes_screen_to_stylus,
)
from remarkable_bridge.text import (
    available_fonts,
    text_to_strokes,
)


def _ui_payload(
    *,
    status: int = 2,
    has_state: int = 2,
    toolbar_open: bool = True,
    zoomed: bool = False,
    drawer_open: bool = False,
    can_draw: bool = True,
    dock: int = 2,
    tool: int = 1,
    p1_color: int = 1,
    p2_color: int = 4,
    p1_brush: int = 2,
    p2_brush: int = 3,
    rect: tuple[int, int, int, int] = (20, 56, 790, 1016),
) -> bytes:
    flags = (
        int(toolbar_open)
        | (int(zoomed) << 1)
        | (int(drawer_open) << 2)
        | (int(can_draw) << 3)
    )
    brushes = (p1_brush & 0x0F) | ((p2_brush & 0x0F) << 4)
    return struct.pack(
        "<BBBBBBBBHHHH",
        status,
        has_state,
        flags,
        dock,
        tool,
        p1_color,
        p2_color,
        brushes,
        rect[0],
        rect[1],
        rect[2],
        rect[3],
    )


class _MockTransport:
    """In-memory bidirectional stream simulating the Paper Pro daemon."""

    def __init__(
        self,
        *,
        allow_write: bool = True,
        allow_screen: bool = True,
        yield_on_draw: bool = False,
        initial_ui: bytes | None = None,
    ) -> None:
        self._out: queue.Queue[bytes] = queue.Queue()
        self._buf = bytearray()
        self._closed = False
        self.received_frames: list[tuple[int, int, bytes]] = []
        self._yield_on_draw = yield_on_draw
        self._on_tap_ui: list[bytes] = []

        flags = (READY_FLAG_ALLOW_WRITE if allow_write else 0) | (
            READY_FLAG_ALLOW_SCREEN if allow_screen else 0
        )
        self._out.put(b"banner\n" + MAGIC + encode_frame(MSG_READY, 0, bytes([PROTO_VERSION, flags])))
        if initial_ui is not None:
            self.push_device_frame(MSG_UI_STATE, 0, initial_ui)

    def push_device_frame(self, msg_type: int, seq: int, payload: bytes) -> None:
        self._out.put(encode_frame(msg_type, seq, payload))

    def read_stdout(self, n: int) -> bytes:
        while len(self._buf) < n:
            if self._closed:
                break
            try:
                chunk = self._out.get(timeout=0.05)
            except queue.Empty:
                continue
            if not chunk:
                self._closed = True
                break
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def write_stdin(self, data: bytes) -> None:
        msg_type, seq, length = decode_header(data[:HEADER_SIZE])
        payload = data[HEADER_SIZE : HEADER_SIZE + length]
        self.received_frames.append((msg_type, seq, payload))

        if msg_type == MSG_PING:
            self.push_device_frame(MSG_PONG, seq, b"")
        elif msg_type == MSG_ABORT:
            self.push_device_frame(MSG_ACK, seq, bytes([AckStatus.OK]))
        elif msg_type == MSG_DRAW_STROKES:
            status = AckStatus.YIELDED if self._yield_on_draw else AckStatus.OK
            self.push_device_frame(MSG_ACK, seq, bytes([status]))
            if self._on_tap_ui:
                self.push_device_frame(MSG_UI_STATE, 0, self._on_tap_ui.pop(0))

    def read_stderr_nonblock(self) -> bytes:
        return b""

    def close(self) -> None:
        self._closed = True
        self._out.put(b"")


def _load_fixture_png(path: Path) -> ScreenFrameEvent:
    rev_rgb = {rgb332_to_rgb_tuple(b): b for b in range(256)}
    data = path.read_bytes()
    assert data.startswith(b"\x89PNG\r\n\x1a\n")
    pos = 8
    w = h = color_type = 0
    idat = bytearray()
    while pos < len(data):
        ln, tag = struct.unpack(">I4s", data[pos : pos + 8])
        chunk = data[pos + 8 : pos + 8 + ln]
        pos += 12 + ln
        if tag == b"IHDR":
            w, h, _bd, color_type, *_ = struct.unpack(">IIBBBBB", chunk)
        elif tag == b"IDAT":
            idat.extend(chunk)
    raw = zlib.decompress(bytes(idat))
    bpp = 1 if color_type == 0 else (3 if color_type == 2 else 4)
    stride = w * bpp
    gray = bytearray(w * h)
    rgb332 = bytearray(w * h) if bpp >= 3 else None
    exact_rgb = bpp >= 3
    prev = bytes(stride)
    for y in range(h):
        ft = raw[y * (stride + 1)]
        row = bytearray(raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)])
        if ft == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif ft == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif ft == 3:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif ft == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                row[i] = (row[i] + pr) & 0xFF
        prev = bytes(row)
        off = y * w
        if bpp == 1:
            gray[off : off + w] = row
        else:
            assert rgb332 is not None
            for x in range(w):
                r, g, b_val = row[x * bpp], row[x * bpp + 1], row[x * bpp + 2]
                gray[off + x] = (r * 77 + g * 150 + b_val * 29) >> 8
                mapped = rev_rgb.get((r, g, b_val))
                if mapped is None:
                    exact_rgb = False
                    mapped = 0
                rgb332[off + x] = mapped
    return ScreenFrameEvent(
        seq=0,
        width=w,
        height=h,
        gray_pixels=bytes(gray),
        rgb332_pixels=bytes(rgb332) if (rgb332 is not None and exact_rgb) else None,
    )


def test_deploy_command_has_size_sha_and_exec() -> None:
    cmd = build_deploy_command(b"ELF_TEST", allow_write=True, allow_screen=True)
    assert "count=8" in cmd
    assert "sha256sum -c -" in cmd
    assert 'exec "$f" "$f" --allow-write --allow-screen' in cmd


def test_split_strokes_into_batches_respects_limits() -> None:
    strokes = [[Point(i, i) for i in range(10)] for _ in range(5)]
    batches = split_strokes_into_batches(strokes, max_strokes=2, max_points=25)
    assert len(batches) == 3
    assert all(len(b) <= 2 for b in batches)
    assert all(sum(len(s) for s in b) <= 25 for b in batches)


def test_screen_coords_and_png_encoder() -> None:
    sx, sy = screen_to_stylus(405, 540)
    assert 5540 <= sx <= 5600
    assert 7660 <= sy <= 7700

    gray_frame = ScreenFrameEvent(seq=0, width=4, height=2, gray_pixels=bytes([255] * 8))
    assert encode_png(gray_frame, color=False).startswith(b"\x89PNG\r\n\x1a\n")

    rgb_frame = ScreenFrameEvent(
        seq=0, width=4, height=4, gray_pixels=bytes([128] * 16), rgb332_pixels=bytes([0xE0] * 16)
    )
    rgb_png = encode_png(rgb_frame, color=True, region=(1, 1, 3, 3))
    assert rgb_png.startswith(b"\x89PNG\r\n\x1a\n")


def test_canvas_primitives_ascii_and_fit() -> None:
    assert len(rect_to_strokes(10, 10, 100, 100)) == 4
    assert len(arrow_to_strokes(10, 50, 90, 50)) == 3
    assert len(circle_to_strokes(200, 200, 50)[0]) == 141

    diagram = "+-----+\n| API |\n+-----+"
    assert len(ascii_box_to_strokes(diagram, x=60, y=100)) >= 7

    c = (
        Canvas()
        .text("Title", x=0, y=0, font="times", size=30)
        .rect(0, 50, 200, 150)
        .arrow(210, 100, 280, 100)
        .circle(340, 100, 50)
        .fit((40, 80, 740, 400), padding=10)
    )
    bb = c.bbox()
    assert bb is not None
    assert bb[0] >= 49.9 and bb[1] >= 89.9
    assert bb[2] <= 730.1 and bb[3] <= 390.1


def test_single_stroke_hershey_fonts() -> None:
    assert "timesr" in available_fonts()
    for style in (None, "Times New Roman", "Times Italic", "sans", "cursive", "gothic"):
        strokes = text_to_strokes("Hello 123", font=style, x=60, y=100, size=30, max_width=400)
        assert len(strokes) >= 5
        assert all(len(s) >= 2 for s in strokes)
    with pytest.raises(ValueError):
        text_to_strokes("Hi", font="nonexistent_font_xyz", x=0, y=0)


def test_svg_to_strokes_and_draw_svg() -> None:
    svg = """
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
      <rect x="0" y="0" width="100" height="100"/>
      <circle cx="50" cy="50" r="25"/>
      <line x1="0" y1="0" x2="100" y2="100"/>
      <polygon points="50,10 90,90 10,90"/>
      <path d="M 10 50 C 30 10, 70 90, 90 50 Q 70 10 50 50 Z"/>
    </svg>
    """
    strokes = svg_to_strokes(svg, x=100, y=200, width=200, height=200)
    assert len(strokes) == 10
    xs = [p.x for s in strokes for p in s]
    ys = [p.y for s in strokes for p in s]
    assert min(xs) >= 99.9 and max(xs) <= 300.1
    assert min(ys) >= 199.9 and max(ys) <= 400.1

    transport = _MockTransport(allow_write=True)
    cfg = BridgeConfig(host="mock", password="", allow_write=True, heartbeat_interval_s=0)
    with Bridge(config=cfg, transport=transport) as rm:
        assert rm.draw_svg(svg, x=100, y=200, width=200) == AckStatus.OK
        assert any(f[0] == MSG_DRAW_STROKES for f in transport.received_frames)


def test_raw_resampling_monotonic_and_bounded() -> None:
    import math

    raw = strokes_screen_to_stylus([[Point(100.0, 300.0), Point(200.0, 300.0)]])
    assert len(raw) == 1
    pts = raw[0]
    assert 8 <= len(pts) <= 12
    assert pts[0] == pts[1] and pts[-1] == pts[-2]
    xs = [p.x for p in pts]
    ys = [p.y for p in pts]
    assert xs == sorted(xs)
    assert min(ys) == max(ys)
    assert pts[0].x < pts[-1].x

    # Curved polyline (circle) must keep per-sample raw step bounded (<= 11 on
    # near-collinear chords and <= 5.0 on curved chords) so xochitl never balloons.
    circle = circle_to_strokes(200, 200, 14, segments=24)
    raw_c = strokes_screen_to_stylus(circle)[0]
    assert raw_c[0] == raw_c[1] and raw_c[-1] == raw_c[-2]
    steps = [math.hypot(b.x - a.x, b.y - a.y) for a, b in zip(raw_c, raw_c[1:]) if a != b]
    assert max(steps) <= 11.0
    assert sum(1 for s in steps if s <= 5.5) / len(steps) >= 0.95


def test_encode_draw_strokes_wire_format_and_clamping() -> None:
    frame = encode_draw_strokes(
        seq=7,
        strokes=[[Point(x=99_999, y=-5, pressure=9999, tilt_x=-20_000, tilt_y=20_000)]],
        tool=DrawTool.RUBBER,
        delay_us=100_000,
    )
    msg_type, seq, length = decode_header(frame[:HEADER_SIZE])
    assert (msg_type, seq, length) == (MSG_DRAW_STROKES, 7, 5 + 2 + 10)
    payload = frame[HEADER_SIZE:]
    tool, delay_us, stroke_count, pt_count = struct.unpack_from("<BHHH", payload, 0)
    assert (tool, delay_us, stroke_count, pt_count) == (1, 0xFFFF, 1, 1)
    x, y, pressure, tx, ty = struct.unpack_from("<HHHhh", payload, 7)
    assert (x, y, pressure, tx, ty) == (11_180, 0, 4096, -9000, 9000)


def test_bridge_live_ui_state_idempotent_ensure_tool_and_using_tool() -> None:
    transport = _MockTransport(
        allow_write=True,
        allow_screen=True,
        initial_ui=_ui_payload(tool=1, dock=2),  # pen1 active on bottom dock
    )
    cfg = BridgeConfig(host="mock", password="", allow_write=True, allow_screen=True, heartbeat_interval_s=0)

    with Bridge(config=cfg, transport=transport) as rm:
        ui = rm.wait_ui_state(timeout=1.0)
        assert ui.active_tool == "pen1"
        assert ui.pen1_brush == "fineliner"
        assert ui.pen2_brush == "highlighter"
        assert rm.can_draw is True

        # Idempotent: ensure_tool("pen1") must NOT tap (avoids opening pen1 drawer!).
        before_draws = len([f for f in transport.received_frames if f[0] == MSG_DRAW_STROKES])
        assert rm.ensure_tool("pen1").active_tool == "pen1"
        assert len([f for f in transport.received_frames if f[0] == MSG_DRAW_STROKES]) == before_draws

        # using_tool("pen2") taps pen2, yields, then restores pen1 on exit.
        transport._on_tap_ui.extend([
            _ui_payload(tool=2, dock=2),  # after tap to pen2
            _ui_payload(tool=1, dock=2),  # after restore tap to pen1
        ])
        with rm.using_tool("pen2", restore=True) as active_ui:
            assert active_ui.active_tool == "pen2"
        assert rm.ui_state is not None and rm.ui_state.active_tool == "pen1"

        # Drawer open must refuse ensure_tool.
        transport.push_device_frame(MSG_UI_STATE, 0, _ui_payload(tool=1, drawer_open=True, can_draw=False))
        rm.wait_ui_state(lambda s: s.drawer_open, timeout=1.0)
        assert rm.can_draw is False
        with pytest.raises(BridgeError):
            rm.ensure_tool("pen2")

        with pytest.raises(ValueError):
            rm.ensure_tool("layers")  # type: ignore[arg-type]

    assert toolbar_slot_center("pen1", dock="right") == (783, 84)
    assert toolbar_slot_center("pen1", dock="bottom") == (86, 1052)
    assert toolbar_slot_center("undo", dock="bottom") == (422, 1052)


def test_bridge_streaming_text_and_yield_stop() -> None:
    transport = _MockTransport(allow_write=True, yield_on_draw=True)
    cfg = BridgeConfig(host="mock", password="", allow_write=True, heartbeat_interval_s=0)

    with Bridge(config=cfg, transport=transport) as rm:
        writer = rm.text_writer(x=100, y=100, font="times", size=30, max_width=500)
        assert writer.stream(["first ", "second ", "third"]) == AckStatus.YIELDED
        draw_frames = [f for f in transport.received_frames if f[0] == MSG_DRAW_STROKES]
        assert len(draw_frames) == 1


def test_bridge_events_pen_and_rm_file() -> None:
    transport = _MockTransport(allow_write=True)
    cfg = BridgeConfig(host="mock", password="", allow_write=True, heartbeat_interval_s=0)
    with Bridge(config=cfg, transport=transport) as rm:
        rm.ping()
        assert rm.abort() == AckStatus.OK
        transport.push_device_frame(MSG_PEN_STATE, 0, bytes([PenStateKind.ACTIVE]))
        rel = b"doc/p1.rm"
        transport.push_device_frame(MSG_RM_FILE, 0, struct.pack("<H", len(rel)) + rel + b"RAW")
        ev_iter = rm.events(timeout=1.0)
        assert next(ev_iter) == PenStateEvent(state=PenStateKind.ACTIVE)
        assert next(ev_iter) == RmFileEvent(rel_path="doc/p1.rm", data=b"RAW")


def test_find_empty_rect_on_blank_written_lined_and_grid_snapshots() -> None:
    snap_dir = Path(__file__).resolve().parents[2] / "fixtures" / "snapshots"
    for name, wrect in (
        ("notebook_blank.png", (20, 56, 748, 1060)),
        ("notebook_written.png", (20, 56, 748, 1060)),
        ("notebook_zoomed.png", (140, 56, 676, 1060)),
        ("notebook_template_lined.png", (20, 56, 790, 1016)),
        ("notebook_template_grid.png", (20, 56, 790, 1016)),
        ("notebook_zoomed_bottom.png", (20, 56, 790, 1016)),
    ):
        path = snap_dir / name
        if not path.is_file():
            pytest.skip(f"Fixture {name} not present")
        frame = _load_fixture_png(path)
        rect = find_empty_rect(frame, writable_rect=wrect)
        assert rect is not None, f"find_empty_rect failed on {name}"
        assert rect[3] - rect[1] + 1 >= 80


def test_mcp_server_registers_minimal_6_tools() -> None:
    import asyncio
    from remarkable_bridge.mcp_server import create_server

    server = create_server()
    tools = asyncio.run(server.list_tools())
    names = {t.name for t in tools}
    assert names == {
        "get_state",
        "get_screen",
        "write_text",
        "draw_svg",
        "erase_region",
        "undo_redo",
    }


def test_mcp_tools_safety_and_auto_reconnect() -> None:
    import asyncio
    import json
    from remarkable_bridge.mcp_server import create_server

    transports: list[_MockTransport] = []

    def _factory() -> Bridge:
        t = _MockTransport(
            allow_write=True,
            allow_screen=True,
            initial_ui=_ui_payload(tool=1, dock=2, p1_color=1, p2_color=5, p1_brush=2, p2_brush=2),
        )
        transports.append(t)
        cfg = BridgeConfig(host="mock", password="", allow_write=True, allow_screen=True, heartbeat_interval_s=0)
        return Bridge(config=cfg, transport=t)

    server = create_server(bridge_factory=_factory)

    async def _call(name: str, args: dict):
        res = await server.call_tool(name, args)
        blocks = res.content if hasattr(res, "content") else (res[0] if isinstance(res, tuple) else res)
        return json.loads(blocks[0].text)

    # 1. get_state reports verified pen1/pen2 state
    st = asyncio.run(_call("get_state", {}))
    assert st["active_tool"] == "pen1"
    assert st["pen2"]["color"] == "red"

    # 2. write_text switches pen2 -> draws -> restores pen1
    t0 = transports[0]
    t0._on_tap_ui.extend([
        _ui_payload(tool=2, dock=2, p1_color=1, p2_color=5, p1_brush=2, p2_brush=2),
        _ui_payload(tool=1, dock=2, p1_color=1, p2_color=5, p1_brush=2, p2_brush=2),
    ])
    res_txt = asyncio.run(_call("write_text", {"text": "Hello", "x": 100, "y": 200, "pen": "pen2"}))
    assert res_txt["status"] == "OK"
    assert res_txt["restored_to"] == "pen1"

    # 3. draw_svg rejects malformed XML cleanly (no crash)
    res_bad = asyncio.run(_call("draw_svg", {"svg_xml": "<svg><broken", "x": 100, "y": 200}))
    assert res_bad["status"] == "REJECTED"

    # 4. white pen2 rejected by BOTH write_text and draw_svg
    t0.push_device_frame(
        MSG_UI_STATE, 0, _ui_payload(tool=1, dock=2, p1_color=1, p2_color=3, p1_brush=2, p2_brush=2)
    )
    res_w1 = asyncio.run(_call("write_text", {"text": "Hi", "x": 100, "y": 200, "pen": "pen2"}))
    res_w2 = asyncio.run(
        _call(
            "draw_svg",
            {"svg_xml": '<svg viewBox="0 0 10 10"><line x1="0" y1="0" x2="10" y2="10"/></svg>', "x": 100, "y": 200, "pen": "pen2"},
        )
    )
    assert res_w1["status"] == "REJECTED" and "white" in res_w1["error"]
    assert res_w2["status"] == "REJECTED" and "white" in res_w2["error"]

    # 5. erase_region clamps to writable_rect
    res_er = asyncio.run(_call("erase_region", {"x0": 0, "y0": 0, "x1": 900, "y1": 1200}))
    assert res_er["status"] == "OK"
    assert res_er["erased_rect"] == [20, 56, 790, 1016]

    # 6. Simulate dead SSH transport -> next call auto-reconnects via factory
    t0.close()
    import time
    time.sleep(0.1)
    st2 = asyncio.run(_call("get_state", {}))
    assert len(transports) == 2
    assert st2["active_tool"] == "pen1"


def test_audit_regressions_svg_arcs_defs_rle_tap_and_full_empty_rect() -> None:
    from remarkable_bridge.protocol import decode_rle_gray

    # SVG elliptical arc + <defs> skipped + invalid viewBox rejected
    svg_arc = """
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
      <defs><rect x="0" y="0" width="100" height="100"/></defs>
      <path d="M 10 50 A 40 40 0 0 1 90 50"/>
    </svg>
    """
    arc_strokes = svg_to_strokes(svg_arc, x=100, y=200, width=100, height=100)
    assert len(arc_strokes) == 1  # <defs> rect skipped, arc parsed as 1 stroke
    assert len(arc_strokes[0]) >= 15

    with pytest.raises(ValueError):
        svg_to_strokes('<svg viewBox="0 0 0 10"><line x1="0" y1="0" x2="5" y2="5"/></svg>', x=0, y=0, width=50)
    with pytest.raises(ValueError):
        svg_to_strokes('<svg viewBox="0 0 10 10"><path d="M 10"/></svg>', x=0, y=0, width=50)

    # RLE expected_len cap prevents unbounded expansion
    with pytest.raises(ValueError):
        decode_rle_gray(bytes([200, 0xFF, 200, 0xFF]), expected_len=100)

    # split_strokes_into_batches rejects max_points < 2
    with pytest.raises(ValueError):
        split_strokes_into_batches([[Point(0, 0), Point(1, 1)]], max_points=1)

    # find_empty_rect returns the full blank band, not truncated to 80px
    blank = ScreenFrameEvent(seq=0, width=810, height=1080, gray_pixels=bytes([255] * (810 * 1080)))
    rect = find_empty_rect(blank, writable_rect=(20, 56, 790, 1016))
    assert rect is not None
    assert rect[3] - rect[1] > 800

    # Bridge.tap preserves 3-point dwell stroke instead of collapsing to 1 point
    transport = _MockTransport(allow_write=True)
    cfg = BridgeConfig(host="mock", password="", allow_write=True, heartbeat_interval_s=0)
    with Bridge(config=cfg, transport=transport) as rm:
        assert rm.tap(100, 200) == AckStatus.OK
        draw_payload = [f[2] for f in transport.received_frames if f[0] == MSG_DRAW_STROKES][0]
        _tool, _delay, _sc, pt_count = struct.unpack_from("<BHHH", draw_payload, 0)
        assert pt_count == 3

    # TextWriter handles CRLF and accented Latin fallback
    st_acc = text_to_strokes("café\r\nnaïve", x=50, y=100, size=24)
    assert len(st_acc) >= 8
