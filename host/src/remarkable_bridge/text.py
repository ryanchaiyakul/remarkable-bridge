"""Fast single-stroke Hershey typography and streaming `TextWriter`."""

from __future__ import annotations

import unicodedata
from typing import Callable, Iterable, Sequence

from HersheyFonts import HersheyFonts

from remarkable_bridge.canvas import Strokes
from remarkable_bridge.protocol import AckStatus, Point

FONT_ALIASES: dict[str, str] = {
    "times": "rowmans",
    "times new roman": "rowmans",
    "times roman": "rowmans",
    "times bold": "timesr",
    "times new roman bold": "timesr",
    "serif": "rowmans",
    "times italic": "rowmans",
    "times new roman italic": "rowmans",
    "italic": "rowmans",
    "sans": "futural",
    "sans-serif": "futural",
    "futura": "futural",
    "arial": "futural",
    "helvetica": "futural",
    "roman": "rowmans",
    "script": "scripts",
    "cursive": "cursive",
    "handwriting": "scripts",
    "gothic": "gothiceng",
    "greek": "greek",
    "math": "mathupp",
}

_ITALIC_ALIASES = frozenset({"times italic", "times new roman italic", "italic"})

_UNICODE_SUBS = str.maketrans(
    {
        "\u2014": "-",
        "\u2013": "-",
        "\u2018": "'",
        "\u2019": "'",
        "\u201c": '"',
        "\u201d": '"',
        "\u2026": "...",
        "\u00a0": " ",
    }
)


_DEFAULT_FONT_NAMES: tuple[str, ...] = tuple(sorted(HersheyFonts().default_font_names))
_DEFAULT_FONT_SET = frozenset(_DEFAULT_FONT_NAMES)


def _normalize_text(text: str) -> str:
    clean = text.translate(_UNICODE_SUBS)
    if not clean.isascii():
        clean = unicodedata.normalize("NFKD", clean).encode("ascii", "ignore").decode("ascii")
    return clean


def available_fonts() -> list[str]:
    """Returns all 32 built-in single-stroke Hershey font names."""
    return list(_DEFAULT_FONT_NAMES)


def resolve_font(name: str | None) -> tuple[str, float]:
    """Resolves a font alias or Hershey name to `(hershey_name, italic_shear)`."""
    if name is None:
        return ("futural", 0.0)
    key = name.strip().lower()
    if key in FONT_ALIASES:
        return (FONT_ALIASES[key], 0.22 if key in _ITALIC_ALIASES else 0.0)
    if key in _DEFAULT_FONT_SET:
        return (key, 0.0)
    raise ValueError(
        f"Unknown single-stroke font {name!r}. Available aliases: {sorted(FONT_ALIASES)} "
        f"or Hershey names: {available_fonts()}"
    )


class _HersheyRenderer:
    def __init__(self, font: str | None, size: float, *, italic: bool | None = None) -> None:
        resolved, default_shear = resolve_font(font)
        self._size = float(size)
        self._shear = (0.22 if italic else 0.0) if italic is not None else default_shear
        self._hf = HersheyFonts()
        self._hf.load_default_font(resolved)
        self._hf.normalize_rendering(self._size)

    def measure(self, text: str) -> float:
        if not text:
            return 0.0
        clean = _normalize_text(text)
        if not clean.strip():
            return len(clean) * self._size * 0.36
        pts = [px for st in self._hf.strokes_for_text(clean) for px, _ in st]
        if not pts:
            return len(clean) * self._size * 0.42
        return (max(pts) - min(pts)) + self._size * 0.14

    def render_line(self, text: str, x: float, y: float, pressure: int) -> Strokes:
        clean = _normalize_text(text)
        if not clean.strip():
            return []
        out: Strokes = []
        s, sh = self._size, self._shear
        for stroke in self._hf.strokes_for_text(clean):
            if len(stroke) < 2:
                continue
            out.append([Point(x + px + sh * py, y + (s - py), pressure) for px, py in stroke])
        return out


def text_to_strokes(
    text: str,
    *,
    x: float,
    y: float,
    size: float = 32.0,
    font: str | None = None,
    max_width: float | None = None,
    line_height: float = 1.4,
    italic: bool | None = None,
    pressure: int = 4095,
) -> Strokes:
    """Renders multi-line single-stroke Hershey text into `810x1080` screen pixels."""
    renderer = _HersheyRenderer(font, size, italic=italic)
    lines: list[str] = []
    for raw_line in text.splitlines() or [""]:
        if max_width is None or not raw_line:
            lines.append(raw_line)
            continue
        cur = ""
        for word in raw_line.split(" "):
            cand = f"{cur} {word}" if cur else word
            if cur and renderer.measure(cand) > max_width:
                lines.append(cur)
                cur = word
            else:
                cur = cand
        lines.append(cur)

    out: Strokes = []
    cur_y = y
    for line in lines:
        if line:
            out.extend(renderer.render_line(line, x, cur_y, pressure))
        cur_y += size * line_height
    return out


class TextWriter:
    """Stateful streaming text cursor for incremental LLM output."""

    def __init__(
        self,
        *,
        x: float,
        y: float,
        size: float = 32.0,
        font: str | None = None,
        max_width: float | None = None,
        line_height: float = 1.4,
        italic: bool | None = None,
        pressure: int = 4095,
        send_fn: Callable[[Sequence[Sequence[Point]]], AckStatus] | None = None,
    ) -> None:
        self.origin_x = float(x)
        self.origin_y = float(y)
        self.cursor_x = float(x)
        self.cursor_y = float(y)
        self.size = float(size)
        self.max_width = max_width
        self.line_height = float(line_height)
        self.pressure = int(pressure)
        self._renderer = _HersheyRenderer(font, size, italic=italic)
        self._send_fn = send_fn

    def newline(self) -> None:
        self.cursor_x = self.origin_x
        self.cursor_y += self.size * self.line_height

    def layout(self, chunk: str) -> Strokes:
        """Converts `chunk` into strokes and advances `(cursor_x, cursor_y)`."""
        chunk = chunk.replace("\r\n", "\n").replace("\r", "\n")
        strokes: Strokes = []
        limit_x = self.origin_x + self.max_width if self.max_width is not None else None
        space_w = self._renderer.measure(" ")

        idx = 0
        n = len(chunk)
        while idx < n:
            ch = chunk[idx]
            if ch == "\n":
                self.newline()
                idx += 1
                continue
            if ch == " ":
                if limit_x is not None and self.cursor_x + space_w > limit_x:
                    self.newline()
                else:
                    self.cursor_x += space_w
                idx += 1
                continue

            end = idx
            while end < n and chunk[end] not in (" ", "\n"):
                end += 1
            word = chunk[idx:end]
            word_w = self._renderer.measure(word)
            if (
                limit_x is not None
                and self.cursor_x > self.origin_x
                and self.cursor_x + word_w > limit_x
            ):
                self.newline()
            strokes.extend(self._renderer.render_line(word, self.cursor_x, self.cursor_y, self.pressure))
            self.cursor_x += word_w
            idx = end

        return strokes

    def write(self, chunk: str) -> AckStatus:
        if self._send_fn is None:
            raise RuntimeError("TextWriter is not attached to a Bridge")
        strokes = self.layout(chunk)
        return self._send_fn(strokes) if strokes else AckStatus.OK

    def stream(self, chunks: Iterable[str]) -> AckStatus:
        """Streams incremental LLM chunks, stopping immediately on YIELDED/ABORTED."""
        last = AckStatus.OK
        for chunk in chunks:
            last = self.write(chunk)
            if last != AckStatus.OK:
                return last
        return last
