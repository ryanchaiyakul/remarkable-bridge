"""Minimal 6-tool MCP server over `remarkable_bridge.Bridge` (`810x1080` screen pixels).

Run: `uv run --project host --extra mcp --env-file .env remarkable-bridge-mcp`
"""

from __future__ import annotations

import atexit
import base64
import json
import threading
from typing import Any, Callable, Literal

from remarkable_bridge.bridge import Bridge, BridgeConfig, BridgeError
from remarkable_bridge.canvas import Canvas, find_empty_rect, strokes_bbox, svg_to_strokes
from remarkable_bridge.protocol import (
    AckStatus,
    PenStateKind,
    UiStateEvent,
    encode_png,
)
from remarkable_bridge.text import text_to_strokes


class _SessionHolder:
    """Lazy, thread-safe holder for a single `Bridge` connection with auto-reconnect."""

    def __init__(self, factory: Callable[[], Bridge] | None = None) -> None:
        self.lock = threading.RLock()
        self._factory = factory
        self._bridge: Bridge | None = None

    def get(self) -> Bridge:
        with self.lock:
            if self._bridge is not None and not self._bridge.is_connected:
                try:
                    self._bridge.close()
                except Exception:
                    pass
                self._bridge = None
            if self._bridge is None:
                if self._factory is not None:
                    rm = self._factory()
                else:
                    cfg = BridgeConfig.from_env(allow_write=True, allow_screen=True)
                    rm = Bridge(config=cfg)
                rm.__enter__()
                self._bridge = rm
            return self._bridge

    def close(self) -> None:
        with self.lock:
            if self._bridge is not None:
                try:
                    self._bridge.close()
                except Exception:
                    pass
                self._bridge = None


def _state_dict(rm: Bridge, ui: UiStateEvent | None) -> dict[str, Any]:
    latest = rm.latest_rm_file
    if ui is None:
        return {
            "ui_status": "unknown",
            "can_draw": False,
            "pen_state": rm.pen_state.name,
            "notebook_open": False,
            "latest_rm_path": latest.rel_path if latest else None,
        }
    return {
        "ui_status": ui.status,
        "can_draw": ui.can_draw and rm.pen_state == PenStateKind.IDLE,
        "pen_state": rm.pen_state.name,
        "notebook_open": ui.notebook_open,
        "toolbar_open": ui.toolbar_open,
        "toolbar_dock": ui.toolbar_dock,
        "drawer_open": ui.drawer_open,
        "zoomed": ui.zoomed,
        "writable_rect": list(ui.writable_rect),
        "active_tool": ui.active_tool,
        "pen1": {"brush": ui.pen1_brush, "color": ui.pen1_color},
        "pen2": {"brush": ui.pen2_brush, "color": ui.pen2_color},
        "latest_rm_path": latest.rel_path if latest else None,
    }


def _preflight_ui(rm: Bridge, *, require_toolbar: bool = False) -> UiStateEvent:
    if rm.pen_state != PenStateKind.IDLE:
        raise BridgeError(f"Physical pen/touch active ({rm.pen_state.name})")
    try:
        ui = rm.wait_ui_state(timeout=1.5)
    except BridgeError:
        rm.capture_screen(color=True)
        ui = rm.wait_ui_state(timeout=1.5)
    if not ui.notebook_open:
        raise BridgeError("Tablet is not currently showing a notebook page")
    if ui.drawer_open:
        raise BridgeError("Refusing to act while a toolbar drawer is open")
    if require_toolbar and not ui.toolbar_open:
        raise BridgeError("Toolbar is collapsed; cannot switch tool or undo/redo")
    return ui


def _check_pen_visibility(ui: UiStateEvent, target_pen: str) -> tuple[str | None, str | None]:
    """Returns `(reject_error, warning)` for the target pen's color and brush."""
    if target_pen == "pen2":
        if ui.pen2_color == "white":
            return ("pen2 color is white (invisible)", None)
        if ui.pen2_brush in ("highlighter", "shader"):
            return (None, f"pen2 brush is {ui.pen2_brush}; output may appear thick")
    elif target_pen == "pen1":
        if ui.pen1_color == "white":
            return ("pen1 color is white (invisible)", None)
        if ui.pen1_brush in ("highlighter", "shader"):
            return (None, f"pen1 brush is {ui.pen1_brush}; output may appear thick")
    return (None, None)


def _clamp_rect(
    rect: tuple[int, int, int, int], bounds: tuple[int, int, int, int]
) -> tuple[int, int, int, int]:
    bx0, by0, bx1, by1 = bounds
    x0 = max(bx0, min(bx1, min(rect[0], rect[2])))
    y0 = max(by0, min(by1, min(rect[1], rect[3])))
    x1 = max(bx0, min(bx1, max(rect[0], rect[2])))
    y1 = max(by0, min(by1, max(rect[1], rect[3])))
    return (x0, y0, x1, y1)


def _bbox_within(
    bb: tuple[float, float, float, float], bounds: tuple[int, int, int, int]
) -> bool:
    wx0, wy0, wx1, wy1 = bounds
    return bb[0] >= wx0 - 0.5 and bb[1] >= wy0 - 0.5 and bb[2] <= wx1 + 0.5 and bb[3] <= wy1 + 0.5


def create_server(bridge_factory: Callable[[], Bridge] | None = None) -> Any:
    """Builds and returns the minimal 6-tool MCP server."""
    try:
        try:
            from mcp.server.mcpserver import MCPServer as _Server
        except ImportError:
            from mcp.server.fastmcp import FastMCP as _Server  # type: ignore[no-redef]
        from mcp.types import ImageContent, TextContent
    except ImportError as exc:
        raise RuntimeError(
            "MCP server requires the optional `mcp` extra: "
            "run `uv sync --project host --extra mcp`"
        ) from exc

    mcp = _Server("remarkable-bridge")
    holder = _SessionHolder(factory=bridge_factory)
    if bridge_factory is None:
        atexit.register(holder.close)

    @mcp.tool()
    def get_state() -> str:
        """Returns zero-cost live UI, pen, brush, color, and page state (no framebuffer capture)."""
        try:
            with holder.lock:
                rm = holder.get()
                ui = rm.ui_state
                if ui is None:
                    try:
                        ui = rm.wait_ui_state(timeout=1.0)
                    except BridgeError:
                        pass
                return json.dumps(_state_dict(rm, ui))
        except (BridgeError, OSError) as exc:
            return json.dumps({"status": "ERROR", "error": str(exc)})

    @mcp.tool()
    def get_screen(
        color: bool = True,
        region: list[int] | None = None,
    ) -> list[Any]:
        """Captures the live 810x1080 Paper Pro screen (true RGB PNG when `color=True`) + UI state."""
        try:
            if region is not None and len(region) != 4:
                return [
                    TextContent(
                        type="text",
                        text=json.dumps(
                            {"status": "REJECTED", "error": "region must be [x0, y0, x1, y1]"}
                        ),
                    )
                ]
            with holder.lock:
                rm = holder.get()
                frame = rm.capture_screen(color=color)
                ui = rm.ui_state
            crop = (region[0], region[1], region[2], region[3]) if region is not None else None
            png = encode_png(frame, color=color, region=crop)
            meta = _state_dict(rm, ui)
            meta["width"] = frame.width
            meta["height"] = frame.height
            if ui is not None and ui.notebook_open:
                empty = find_empty_rect(frame, writable_rect=ui.writable_rect)
                meta["suggested_empty_rect"] = list(empty) if empty else None
            return [
                ImageContent(
                    type="image",
                    data=base64.b64encode(png).decode("ascii"),
                    mimeType="image/png",
                ),
                TextContent(type="text", text=json.dumps(meta)),
            ]
        except (BridgeError, ValueError, OSError) as exc:
            return [
                TextContent(type="text", text=json.dumps({"status": "ERROR", "error": str(exc)}))
            ]

    @mcp.tool()
    def write_text(
        text: str,
        x: int | None = None,
        y: int | None = None,
        max_width: int | None = None,
        size: float = 32.0,
        font: str | None = None,
        pen: Literal["pen2", "pen1", "current"] = "pen2",
        restore_pen: bool = True,
    ) -> str:
        """Writes text in canonical 810x1080 pixels with safety checks and atomic pen2->pen1 scoping."""
        try:
            with holder.lock:
                rm = holder.get()
                ui = _preflight_ui(rm, require_toolbar=(pen != "current"))
                wx0, wy0, wx1, wy1 = ui.writable_rect
                if x is None or y is None:
                    frame = rm.capture_screen(color=False)
                    empty = find_empty_rect(frame, writable_rect=ui.writable_rect)
                    if empty is None:
                        return json.dumps({"status": "REJECTED", "error": "No empty band found"})
                    px, py = empty[0], empty[1]
                    avail_w = float(empty[2] - empty[0])
                else:
                    px = max(wx0, min(wx1 - 20, x))
                    py = max(wy0, min(wy1 - 20, y))
                    avail_w = float(wx1 - px)
                eff_max_w = min(avail_w, float(max_width)) if max_width is not None else avail_w

                target_pen = pen if pen != "current" else ui.active_tool
                reject_err, warning = _check_pen_visibility(ui, target_pen)
                if reject_err is not None:
                    return json.dumps({"status": "REJECTED", "error": reject_err})

                strokes = text_to_strokes(
                    text, x=px, y=py, size=size, font=font, max_width=eff_max_w
                )
                if not strokes:
                    return json.dumps({"status": "REJECTED", "error": "Text produced no strokes"})
                bb = strokes_bbox(strokes)
                if bb is not None and not _bbox_within(bb, ui.writable_rect):
                    return json.dumps(
                        {
                            "status": "REJECTED",
                            "error": (
                                f"Text bbox {[int(round(v)) for v in bb]} exceeds "
                                f"writable_rect {list(ui.writable_rect)}"
                            ),
                        }
                    )

                prev_tool = ui.active_tool
                if pen == "current":
                    if not ui.can_draw:
                        return json.dumps(
                            {
                                "status": "REJECTED",
                                "error": f"Active tool {ui.active_tool!r} cannot draw",
                            }
                        )
                    status = rm.draw(strokes)
                    restored_to = None
                else:
                    with rm.using_tool(pen, restore=restore_pen):
                        status = rm.draw(strokes)
                    post_ui = rm.ui_state
                    restored_to = (
                        post_ui.active_tool
                        if (restore_pen and post_ui is not None and prev_tool != pen)
                        else None
                    )

                rect = [int(round(v)) for v in bb] if bb else [px, py, int(px + eff_max_w), py]
                return json.dumps(
                    {
                        "status": status.name,
                        "rect": rect,
                        "pen_used": target_pen,
                        "restored_to": restored_to,
                        "warning": warning,
                    }
                )
        except (BridgeError, ValueError, OSError) as exc:
            return json.dumps({"status": "REJECTED", "error": str(exc)})

    @mcp.tool()
    def draw_svg(
        svg_xml: str,
        x: int | None = None,
        y: int | None = None,
        width: int | None = None,
        height: int | None = None,
        pen: Literal["pen2", "pen1", "current"] = "pen2",
        restore_pen: bool = True,
    ) -> str:
        """Renders an arbitrary SVG in canonical 810x1080 pixels with auto-placement & pen scoping."""
        try:
            with holder.lock:
                rm = holder.get()
                ui = _preflight_ui(rm, require_toolbar=(pen != "current"))
                wx0, wy0, wx1, wy1 = ui.writable_rect

                target_pen = pen if pen != "current" else ui.active_tool
                reject_err, warning = _check_pen_visibility(ui, target_pen)
                if reject_err is not None:
                    return json.dumps({"status": "REJECTED", "error": reject_err})

                if x is None or y is None:
                    frame = rm.capture_screen(color=False)
                    empty = find_empty_rect(
                        frame, writable_rect=ui.writable_rect, min_height_px=120
                    )
                    if empty is None:
                        return json.dumps({"status": "REJECTED", "error": "No empty band found"})
                    px, py = empty[0], empty[1]
                    avail_w = float(empty[2] - empty[0])
                    avail_h = float(empty[3] - empty[1])
                    eff_w = min(avail_w, float(width if width is not None else min(520, avail_w)))
                    eff_h = min(avail_h, float(height)) if height is not None else avail_h
                else:
                    px = max(wx0, min(wx1 - 20, x))
                    py = max(wy0, min(wy1 - 20, y))
                    eff_w = min(
                        float(wx1 - px), float(width if width is not None else min(520, wx1 - px))
                    )
                    eff_h = float(min(height, wy1 - py)) if height is not None else None

                strokes = svg_to_strokes(svg_xml, x=px, y=py, width=eff_w, height=eff_h)
                if not strokes:
                    return json.dumps({"status": "REJECTED", "error": "SVG produced no strokes"})
                bb = strokes_bbox(strokes)
                if bb is not None and not _bbox_within(bb, ui.writable_rect):
                    fitted = Canvas().add(strokes).fit(
                        (px, py, min(wx1, px + eff_w), wy1), padding=0.0
                    )
                    strokes = fitted.strokes
                    bb = strokes_bbox(strokes)
                if bb is not None and not _bbox_within(bb, ui.writable_rect):
                    return json.dumps(
                        {
                            "status": "REJECTED",
                            "error": (
                                f"SVG bbox {[int(round(v)) for v in bb]} exceeds "
                                f"writable_rect {list(ui.writable_rect)}"
                            ),
                        }
                    )

                prev_tool = ui.active_tool
                if pen == "current":
                    if not ui.can_draw:
                        return json.dumps(
                            {
                                "status": "REJECTED",
                                "error": f"Active tool {ui.active_tool!r} cannot draw",
                            }
                        )
                    status = rm.draw(strokes)
                    restored_to = None
                else:
                    with rm.using_tool(pen, restore=restore_pen):
                        status = rm.draw(strokes)
                    post_ui = rm.ui_state
                    restored_to = (
                        post_ui.active_tool
                        if (restore_pen and post_ui is not None and prev_tool != pen)
                        else None
                    )

                rect = [int(round(v)) for v in bb] if bb else [px, py, int(px + eff_w), py]
                return json.dumps(
                    {
                        "status": status.name,
                        "rect": rect,
                        "pen_used": target_pen,
                        "restored_to": restored_to,
                        "warning": warning,
                    }
                )
        except (BridgeError, ValueError, OSError) as exc:
            return json.dumps({"status": "REJECTED", "error": str(exc)})

    @mcp.tool()
    def erase_region(x0: int, y0: int, x1: int, y1: int) -> str:
        """Erases a rectangle clamped to `writable_rect` using the hardware rubber tool."""
        try:
            with holder.lock:
                rm = holder.get()
                ui = _preflight_ui(rm)
                cx0, cy0, cx1, cy1 = _clamp_rect((x0, y0, x1, y1), ui.writable_rect)
                if cx1 <= cx0 or cy1 <= cy0:
                    return json.dumps(
                        {"status": "REJECTED", "error": "Region outside writable canvas"}
                    )
                status = rm.erase_rect(cx0, cy0, cx1, cy1)
                return json.dumps({"status": status.name, "erased_rect": [cx0, cy0, cx1, cy1]})
        except (BridgeError, ValueError, OSError) as exc:
            return json.dumps({"status": "REJECTED", "error": str(exc)})

    @mcp.tool()
    def undo_redo(action: Literal["undo", "redo"], count: int = 1) -> str:
        """Safely taps undo or redo (1..5 times) when the notebook toolbar is open."""
        try:
            with holder.lock:
                rm = holder.get()
                _preflight_ui(rm, require_toolbar=True)
                steps = max(1, min(5, int(count)))
                completed = 0
                last = AckStatus.OK
                for _ in range(steps):
                    last = rm.undo() if action == "undo" else rm.redo()
                    if last != AckStatus.OK:
                        break
                    completed += 1
                return json.dumps(
                    {"status": last.name, "action": action, "count": completed}
                )
        except (BridgeError, ValueError, OSError) as exc:
            return json.dumps({"status": "REJECTED", "error": str(exc)})

    return mcp


def main() -> None:
    server = create_server()
    server.run()


if __name__ == "__main__":
    main()
