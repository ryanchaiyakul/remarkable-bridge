"""Tap-`pen2`-to-invoke AI assistant for reMarkable Paper Pro.

Workflow:
  1. Write notes, questions, or follow-up comments normally in `pen1` (black).
     While `pen1` is active, zero captures and zero LLM calls happen.
  2. Tap `pen2` (red) on the toolbar to invoke the AI.
  3. The assistant reads the page with any OpenAI-compatible vision model,
     writes its response (text and/or SVG diagram) in `pen2`, and automatically
     switches back to `pen1` when finished.
  4. AI-only erase: the assistant tracks every block it wrote (`ai_1`, `ai_2`, ...)
     and may replace its own previous block ONLY if no `pen1` user ink is inside it.

Env: LLM_BASE_URL (default http://localhost:11434/v1), LLM_API_KEY, LLM_MODEL.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import time
import urllib.error
import urllib.request
from typing import Any

from remarkable_bridge import (
    AckStatus,
    Bridge,
    Canvas,
    ScreenFrameEvent,
    UiStateEvent,
    find_empty_rect,
)
from remarkable_bridge.canvas import strokes_bbox
from remarkable_bridge.protocol import encode_png, rgb332_to_rgb_tuple
from remarkable_bridge.text import text_to_strokes

SYSTEM_PROMPT = """\
You are a concise handwritten-note assistant looking at an 810x1080 reMarkable page.
- User handwriting is pen1 (black/dark ink); your previous replies are pen2 (colored/red ink).

The user tapped pen2 to ask you to respond. Follow natural paper cues:
- RESPOND TO: unanswered questions ending in `?`, underlined/circled/starred (`*`) items to
  explain or expand, explicit requests ("draw...", "summarize..."), or a pen1 follow-up near
  one of your pen2 replies.
- PLACEMENT: if an arrow (`->`) points to empty space or an empty box is drawn, place `region`
  there; otherwise place `region` in open space right below/beside the marked item (or null).
- IGNORE: plain unmarked notes and items that already have a nearby pen2 reply.

Return STRICT JSON only (no markdown fences):
{
  "action": "reply" | "none",
  "replace_id": null | "ai_1",
  "region": null | [x0, y0, x1, y1],
  "text": "brief plain ASCII reply (1-5 short lines)",
  "svg": null | "<svg viewBox=\"0 0 240 160\">...</svg>"
}
Rules:
- Set `replace_id` ONLY if the user asked to edit/shorten/redo one of your listed AI blocks.
- `region`: normalized 0..1000 coords of an EMPTY area (never over existing ink), or null.
- `svg`: minimal line art only when a diagram/tree/sketch helps (drawn below `text`), else null.
"""


def _encode_vlm_png(frame: ScreenFrameEvent) -> bytes:
    """2x min-luma downsample (405x540 RGB PNG): 4x fewer VLM tokens, crisp thin ink."""
    rgb332 = frame.rgb332_pixels
    if rgb332 is None:
        return encode_png(frame, color=False)
    w, h, gray = frame.width, frame.height, frame.gray_pixels
    dw, dh = w // 2, h // 2
    out_rgb = bytearray(dw * dh)
    out_gray = bytearray(dw * dh)
    for y in range(dh):
        r0, r1 = (y * 2) * w, (y * 2 + 1) * w
        dst_row = y * dw
        for x in range(dw):
            c0 = x * 2
            best, bg = r0 + c0, gray[r0 + c0]
            for cand in (r0 + c0 + 1, r1 + c0, r1 + c0 + 1):
                if gray[cand] < bg:
                    best, bg = cand, gray[cand]
            out_rgb[dst_row + x] = rgb332[best]
            out_gray[dst_row + x] = bg
    return encode_png(
        ScreenFrameEvent(0, dw, dh, bytes(out_gray), frame.format, bytes(out_rgb)), color=True
    )


def _has_neutral_dark_ink(frame: ScreenFrameEvent, rect: tuple[int, int, int, int]) -> bool:
    """True if `rect` contains dark neutral (`pen1` black) user ink — blocks AI erase."""
    rgb332 = frame.rgb332_pixels
    if rgb332 is None:
        return True
    w = frame.width
    x0, y0, x1, y1 = rect
    dark_neutral = 0
    for y in range(max(0, y0), min(frame.height, y1)):
        row = y * w
        for x in range(max(0, x0), min(w, x1)):
            r, g, b = rgb332_to_rgb_tuple(rgb332[row + x])
            if max(r, g, b) < 120 and (max(r, g, b) - min(r, g, b)) < 40:
                dark_neutral += 1
                if dark_neutral >= 12:
                    return True
    return False


def _query_vision_llm(
    png_bytes: bytes,
    ai_blocks: dict[str, tuple[int, int, int, int]],
    *,
    base_url: str,
    api_key: str,
    model: str,
    timeout_s: float = 45.0,
) -> dict[str, Any]:
    url = base_url.rstrip("/") + "/chat/completions"
    b64 = base64.b64encode(png_bytes).decode("ascii")
    block_note = (
        "Existing AI-owned blocks (replaceable via replace_id): "
        + ", ".join(f"{k}={list(v)}" for k, v in ai_blocks.items())
        if ai_blocks
        else "No existing AI blocks on this page."
    )
    payload: dict[str, Any] = {
        "model": model,
        "temperature": 0.2,
        "response_format": {"type": "json_object"},
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": f"{block_note}\nRespond with JSON only."},
                    {"type": "image_url", "image_url": {"url": f"data:image/png;base64,{b64}"}},
                ],
            },
        ],
    }
    if os.environ.get("LLM_NO_THINK") == "1" or (
        os.environ.get("LLM_THINKING", "0") != "1"
        and ("127.0.0.1" in base_url or "localhost" in base_url)
    ):
        payload["chat_template_kwargs"] = {"enable_thinking": False}

    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    req = urllib.request.Request(
        url, data=json.dumps(payload).encode("utf-8"), headers=headers, method="POST"
    )
    with urllib.request.urlopen(req, timeout=timeout_s) as resp:
        content = json.loads(resp.read().decode("utf-8"))["choices"][0]["message"]["content"].strip()
    if content.startswith("```"):
        content = content.strip("`").lstrip("json").strip()
    return json.loads(content)


def _fit_text(text: str, rect: tuple[int, int, int, int]) -> list[list[Any]] | None:
    x0, y0, x1, y1 = rect
    max_w, max_h = float(x1 - x0), float(y1 - y0)
    if max_w < 80 or max_h < 24:
        return None
    for size in (24.0, 20.0, 18.0, 16.0):
        strokes = text_to_strokes(text, x=x0, y=y0, size=size, font="sans", max_width=max_w)
        bb = strokes_bbox(strokes)
        if bb is None or (bb[3] - bb[1]) <= max_h:
            return strokes
    return None


def _resolve_target(
    frame: ScreenFrameEvent, ui: UiStateEvent, norm_region: list[Any] | None
) -> tuple[int, int, int, int] | None:
    wx0, wy0, wx1, wy1 = ui.writable_rect
    if isinstance(norm_region, list) and len(norm_region) == 4:
        rx0 = max(wx0 + 10, int(round(float(norm_region[0]) * frame.width / 1000.0)))
        ry0 = max(wy0 + 10, int(round(float(norm_region[1]) * frame.height / 1000.0)))
        rx1 = min(wx1 - 10, int(round(float(norm_region[2]) * frame.width / 1000.0)))
        ry1 = min(wy1 - 10, int(round(float(norm_region[3]) * frame.height / 1000.0)))
        if rx1 - rx0 >= 80 and ry1 - ry0 >= 40:
            empty = find_empty_rect(
                frame, writable_rect=(rx0, ry0, rx1, ry1), min_height_px=36, margin_px=4
            )
            if empty is not None:
                return empty
    return find_empty_rect(frame, writable_rect=ui.writable_rect, min_height_px=70)


def _invoke_once(
    rm: Bridge,
    ai_blocks: dict[str, tuple[int, int, int, int]],
    *,
    base_url: str,
    api_key: str,
    model: str,
) -> None:
    ui = rm.ui_state or rm.wait_ui_state(timeout=3.0)
    if not ui.notebook_open or ui.drawer_open:
        return

    frame = rm.capture_screen(color=True)
    t0 = time.monotonic()
    try:
        reply = _query_vision_llm(
            _encode_vlm_png(frame), ai_blocks, base_url=base_url, api_key=api_key, model=model
        )
    except (urllib.error.URLError, TimeoutError, ValueError, KeyError) as exc:
        print(f"LLM error: {exc}", flush=True)
        return

    print(f"LLM ({time.monotonic() - t0:.1f}s): {json.dumps(reply)}", flush=True)
    if reply.get("action") != "reply":
        return

    target: tuple[int, int, int, int] | None = None
    rep_id = reply.get("replace_id")
    if isinstance(rep_id, str) and rep_id in ai_blocks:
        owned = ai_blocks[rep_id]
        if _has_neutral_dark_ink(frame, owned):
            print(f"Refusing erase of {rep_id}: user pen1 ink detected inside block", flush=True)
        else:
            print(f"Replacing AI block {rep_id} {owned}...", flush=True)
            if rm.erase_rect(*owned) == AckStatus.OK:
                del ai_blocks[rep_id]
                target = owned

    if target is None:
        target = _resolve_target(frame, ui, reply.get("region"))
    if target is None:
        print("No empty space available.", flush=True)
        return

    text = (reply.get("text") or "").strip()
    svg_xml = reply.get("svg")
    strokes: list[list[Any]] = []

    if text:
        strokes = _fit_text(text, target) or []
        if not strokes:
            fb = find_empty_rect(frame, writable_rect=ui.writable_rect, min_height_px=80)
            if fb is not None:
                target = fb
                strokes = _fit_text(text, target) or text_to_strokes(
                    text, x=target[0], y=target[1], size=18.0, font="sans",
                    max_width=float(target[2] - target[0]),
                )

    if isinstance(svg_xml, str) and "<svg" in svg_xml:
        svg_rect = target
        if strokes and (bb := strokes_bbox(strokes)) is not None:
            sy0 = int(bb[3]) + 14
            wx0, _, wx1, wy1 = ui.writable_rect
            svg_rect = (
                (target[0], sy0, target[2], target[3])
                if (target[3] - sy0) >= 70
                else (
                    find_empty_rect(
                        frame, writable_rect=(wx0, min(wy1 - 1, sy0), wx1, wy1), min_height_px=70
                    )
                    or (wx0 + 20, sy0, wx1 - 20, min(wy1 - 10, sy0 + 180))
                )
            )
        try:
            strokes.extend(
                Canvas()
                .svg(svg_xml, x=0, y=0, width=max(40, svg_rect[2] - svg_rect[0]))
                .fit(svg_rect, padding=6.0)
                .strokes
            )
        except ValueError:
            pass

    if not strokes:
        return

    with rm.using_tool("pen2", restore=False):
        status = rm.draw(strokes)
    if status == AckStatus.OK and (bb := strokes_bbox(strokes)) is not None:
        block_id = f"ai_{len(ai_blocks) + 1}"
        ai_blocks[block_id] = (
            max(0, int(bb[0]) - 6),
            max(0, int(bb[1]) - 6),
            min(frame.width, int(bb[2]) + 6),
            min(frame.height, int(bb[3]) + 6),
        )
        print(f"Wrote {block_id} at {ai_blocks[block_id]}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="Tap-pen2-to-invoke AI assistant")
    parser.add_argument("--once", action="store_true", help="Invoke once immediately and exit")
    args = parser.parse_args()

    base_url = os.environ.get("LLM_BASE_URL", "http://localhost:11434/v1")
    api_key = os.environ.get("LLM_API_KEY", "")
    model = os.environ.get("LLM_MODEL", "qwen2.5vl")
    ai_blocks: dict[str, tuple[int, int, int, int]] = {}

    with Bridge.connect(allow_write=True, allow_screen=True) as rm:
        ui = rm.wait_ui_state(timeout=5.0)
        print(f"Ready | {model} @ {base_url} | tap pen2 on toolbar to invoke AI", flush=True)

        if args.once:
            _invoke_once(rm, ai_blocks, base_url=base_url, api_key=api_key, model=model)
            rm.ensure_tool("pen1")
            return

        prev_tool = ui.active_tool
        while rm.is_connected:
            for ev in rm.events(timeout=0.5):
                if not isinstance(ev, UiStateEvent) or ev.status != "verified":
                    continue
                if (
                    ev.active_tool == "pen2"
                    and prev_tool != "pen2"
                    and ev.notebook_open
                    and not ev.drawer_open
                ):
                    print("pen2 tapped — invoking AI...", flush=True)
                    _invoke_once(rm, ai_blocks, base_url=base_url, api_key=api_key, model=model)
                    try:
                        rm.ensure_tool("pen1")
                    except Exception:
                        pass
                    prev_tool = (rm.ui_state.active_tool if rm.ui_state else "pen1")
                else:
                    prev_tool = ev.active_tool


if __name__ == "__main__":
    main()
