//! Formally verifiable, `#![no_std]` UI state machine and integer-only
//! Paper Pro `810x1080` screen observer.
//!
//! Tracks rich UI state strictly while `OnNotebook`; everything outside a
//! notebook page (My Files, Settings, Page Overview, Sleep, etc.) collapses
//! into `UiState::OffNotebook`.

/// Canonical Paper Pro downsampled screen width (`810`).
pub const SCREEN_WIDTH: usize = 810;
/// Canonical Paper Pro downsampled screen height (`1080`).
pub const SCREEN_HEIGHT: usize = 1080;

/// Toolbar dock edge in canonical `810x1080` portrait coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ToolbarDock {
    None = 0,
    Right = 1,
    Bottom = 2,
}

/// Highlighted toolbar tool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ActiveTool {
    Unknown = 0,
    Pen1 = 1,
    Pen2 = 2,
    Text = 3,
    Eraser = 4,
    Selection = 5,
    Layers = 6,
}

/// Detected pen swatch color from RGB332 pen slot indicator dots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PenColor {
    Unknown = 0,
    Black = 1,
    Gray = 2,
    White = 3,
    Yellow = 4,
    Red = 5,
    Green = 6,
    Blue = 7,
    Magenta = 8,
    Cyan = 9,
    Other = 10,
}

/// Detected pen brush type from the 16x20 toolbar nib icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PenBrush {
    Unknown = 0,
    Ballpoint = 1,
    Fineliner = 2,
    Highlighter = 3,
    Marker = 4,
    Pencil = 5,
    MechanicalPencil = 6,
    Paintbrush = 7,
    Calligraphy = 8,
    Shader = 9,
}

/// Axis-aligned writable canvas rectangle in canonical `810x1080` screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritableRect {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl WritableRect {
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.x0 < self.x1
            && self.y0 < self.y1
            && (self.x1 as usize) <= SCREEN_WIDTH
            && (self.y1 as usize) <= SCREEN_HEIGHT
    }
}

/// Detailed UI state while on a notebook page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotebookState {
    pub toolbar_open: bool,
    pub toolbar_dock: ToolbarDock,
    pub zoomed: bool,
    pub drawer_open: bool,
    pub active_tool: ActiveTool,
    pub pen1_color: PenColor,
    pub pen2_color: PenColor,
    pub pen1_brush: PenBrush,
    pub pen2_brush: PenBrush,
    pub writable_rect: WritableRect,
}

/// Coarse top-level screen state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiState {
    OffNotebook,
    OnNotebook(NotebookState),
}

/// Freshness-tracked UI status maintained by [`UiStateFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiStatus {
    Unknown,
    Stale(Option<UiState>),
    Verified(UiState),
}

/// Events driving [`UiStateFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiEvent {
    /// Any physical input (pen, finger, folio, power) invalidates verified state.
    PhysicalInput,
    /// Host tapped or modified UI; requires fresh observation to re-verify.
    HostAction,
    /// Fresh screen observation reconciled from the `xochitl` framebuffer.
    FrameObserved(UiState),
}

/// Formal freshness & safety FSM for notebook UI state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiStateFsm {
    status: UiStatus,
}

impl Default for UiStateFsm {
    fn default() -> Self {
        Self::new()
    }
}

impl UiStateFsm {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            status: UiStatus::Unknown,
        }
    }

    #[must_use]
    pub const fn status(&self) -> UiStatus {
        self.status
    }

    /// Strict safety invariant: drawing pen strokes is only allowed when the UI
    /// is freshly `Verified` on a notebook page with no open drawer, a valid
    /// `writable_rect`, and either an active pen tool (`Pen1` / `Pen2`) or a
    /// collapsed toolbar whose persisted tool is not a non-pen tool.
    /// `Text`, `Eraser`, `Selection`, and `Layers` are detect-only.
    #[must_use]
    pub const fn can_draw(&self) -> bool {
        match self.status {
            UiStatus::Verified(UiState::OnNotebook(nb)) => {
                if nb.drawer_open || !nb.writable_rect.is_valid() {
                    return false;
                }
                if !nb.toolbar_open {
                    return matches!(
                        nb.active_tool,
                        ActiveTool::Pen1 | ActiveTool::Pen2 | ActiveTool::Unknown
                    );
                }
                matches!(nb.active_tool, ActiveTool::Pen1 | ActiveTool::Pen2)
            }
            UiStatus::Unknown | UiStatus::Stale(_) | UiStatus::Verified(UiState::OffNotebook) => {
                false
            }
        }
    }

    /// Advances the FSM on `event` and returns the new [`UiStatus`].
    ///
    /// When the toolbar collapses (`!nb.toolbar_open`), preserves the last known
    /// `active_tool`, `pen1_color`, and `pen2_color` from the previous notebook
    /// state so tool state stays persistent across collapse/expand.
    pub fn step(&mut self, event: UiEvent) -> UiStatus {
        self.status = match event {
            UiEvent::PhysicalInput | UiEvent::HostAction => match self.status {
                UiStatus::Unknown => UiStatus::Unknown,
                UiStatus::Stale(last) => UiStatus::Stale(last),
                UiStatus::Verified(state) => UiStatus::Stale(Some(state)),
            },
            UiEvent::FrameObserved(state) => {
                let prev_nb = match self.status {
                    UiStatus::Verified(UiState::OnNotebook(p))
                    | UiStatus::Stale(Some(UiState::OnNotebook(p))) => Some(p),
                    _ => None,
                };
                let merged = match (state, prev_nb) {
                    (UiState::OnNotebook(mut nb), Some(prev)) if !nb.toolbar_open => {
                        if matches!(nb.active_tool, ActiveTool::Unknown)
                            && !matches!(prev.active_tool, ActiveTool::Unknown | ActiveTool::Layers)
                        {
                            nb.active_tool = prev.active_tool;
                        }
                        if matches!(nb.pen1_color, PenColor::Unknown) {
                            nb.pen1_color = prev.pen1_color;
                        }
                        if matches!(nb.pen2_color, PenColor::Unknown) {
                            nb.pen2_color = prev.pen2_color;
                        }
                        if matches!(nb.pen1_brush, PenBrush::Unknown) {
                            nb.pen1_brush = prev.pen1_brush;
                        }
                        if matches!(nb.pen2_brush, PenBrush::Unknown) {
                            nb.pen2_brush = prev.pen2_brush;
                        }
                        UiState::OnNotebook(nb)
                    }
                    (st, _) => st,
                };
                UiStatus::Verified(merged)
            }
        };
        self.status
    }
}

// Right-hand toolbar slot Y-bounds (56px uniform pitch).
const RIGHT_SLOTS: [(ActiveTool, usize, usize); 6] = [
    (ActiveTool::Layers, 336, 392),
    (ActiveTool::Text, 168, 224),
    (ActiveTool::Eraser, 224, 280),
    (ActiveTool::Selection, 280, 336),
    (ActiveTool::Pen1, 56, 112),
    (ActiveTool::Pen2, 112, 168),
];

// Bottom-docked toolbar slot X-bounds (56px uniform pitch, y=1024..1080).
// Checked with Layers/Text/Eraser/Selection before Pen1/Pen2 because tapping
// Layers or Text (T) leaves the previous tool highlighted alongside it.
const BOTTOM_SLOTS: [(ActiveTool, usize, usize); 6] = [
    (ActiveTool::Layers, 338, 394),
    (ActiveTool::Text, 170, 226),
    (ActiveTool::Eraser, 226, 282),
    (ActiveTool::Selection, 282, 338),
    (ActiveTool::Pen1, 58, 114),
    (ActiveTool::Pen2, 114, 170),
];

/// Frame pixel source for zero-allocation ROI-only screen observation.
#[derive(Clone, Copy)]
enum LumaSource<'a> {
    Gray(&'a [u8]),
    Rgb332(&'a [u8]),
}

impl<'a> LumaSource<'a> {
    #[inline]
    fn len(self) -> usize {
        match self {
            Self::Gray(b) | Self::Rgb332(b) => b.len(),
        }
    }

    #[inline]
    fn luma_at(self, idx: usize) -> Option<u8> {
        match self {
            Self::Gray(b) => b.get(idx).copied(),
            Self::Rgb332(b) => b.get(idx).map(|&px| {
                let (r, g, b_val) = rgb332_to_rgb(px);
                (((r as u32) * 77 + (g as u32) * 150 + (b_val as u32) * 29) >> 8) as u8
            }),
        }
    }
}

/// Returns `(hits, total)` of pixels in `[x0..x1, y0..y1]` with `lo <= v <= hi`.
fn region_count(
    src: LumaSource<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    lo: u8,
    hi: u8,
) -> (u32, u32) {
    let mut hits: u32 = 0;
    let mut total: u32 = 0;
    let mut y = y0;
    while y < y1 {
        let row_off = y.saturating_mul(SCREEN_WIDTH);
        let mut x = x0;
        while x < x1 {
            if let Some(v) = src.luma_at(row_off.saturating_add(x)) {
                if v >= lo && v <= hi {
                    hits = hits.saturating_add(1);
                }
                total = total.saturating_add(1);
            }
            x += 1;
        }
        y += 1;
    }
    (hits, if total == 0 { 1 } else { total })
}

/// Returns integer fraction in basis points (`0..=10000`, where `10000 == 1.0`).
fn region_bps(
    src: LumaSource<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    lo: u8,
    hi: u8,
) -> u32 {
    let (hits, total) = region_count(src, x0, y0, x1, y1, lo, hi);
    ((hits as u64 * 10_000) / total as u64) as u32
}

/// Returns mean luma (`0..=255`) in `[x0..x1, y0..y1]`.
fn region_mean_luma(src: LumaSource<'_>, x0: usize, y0: usize, x1: usize, y1: usize) -> u32 {
    let mut acc: u64 = 0;
    let mut total: u64 = 0;
    let mut y = y0;
    while y < y1 {
        let row_off = y.saturating_mul(SCREEN_WIDTH);
        let mut x = x0;
        while x < x1 {
            if let Some(v) = src.luma_at(row_off.saturating_add(x)) {
                acc = acc.saturating_add(v as u64);
                total = total.saturating_add(1);
            }
            x += 1;
        }
        y += 1;
    }
    acc.checked_div(total).map_or(255, |v| v as u32)
}

/// Expands an 8-bit `RGB332` byte to `(r, g, b)` in `0..=255`.
#[must_use]
pub const fn rgb332_to_rgb(px: u8) -> (u8, u8, u8) {
    let r = (((px >> 5) & 0x07) as u16 * 255 / 7) as u8;
    let g = (((px >> 2) & 0x07) as u16 * 255 / 7) as u8;
    let b = ((px & 0x03) as u16 * 255 / 3) as u8;
    (r, g, b)
}

#[must_use]
const fn classify_rgb(r: u8, g: u8, b: u8) -> PenColor {
    let max_c = if r >= g && r >= b {
        r
    } else if g >= b {
        g
    } else {
        b
    };
    let min_c = if r <= g && r <= b {
        r
    } else if g <= b {
        g
    } else {
        b
    };
    if max_c - min_c < 40 {
        if max_c < 80 {
            return PenColor::Black;
        }
        if min_c > 210 {
            return PenColor::White;
        }
        return PenColor::Gray;
    }
    if r >= 180 && g >= 180 && b <= 140 {
        return PenColor::Yellow;
    }
    if r >= 180 && g <= 110 && b >= 140 {
        return PenColor::Magenta;
    }
    if r <= 110 && g >= 160 && b >= 160 {
        return PenColor::Cyan;
    }
    if (r as u16) >= (g as u16) + 50 && (r as u16) >= (b as u16) + 50 {
        return PenColor::Red;
    }
    if (g as u16) >= (r as u16) + 40 && (g as u16) >= (b as u16) + 40 {
        return PenColor::Green;
    }
    if (b as u16) >= (r as u16) + 40 && (b as u16) >= (g as u16) + 40 {
        return PenColor::Blue;
    }
    PenColor::Other
}

fn detect_pen_color_box(
    rgb332: &[u8],
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    gray_min: u32,
    white_min: Option<u32>,
) -> PenColor {
    let mut yellow = 0u32;
    let mut red = 0u32;
    let mut blue = 0u32;
    let mut green = 0u32;
    let mut magenta = 0u32;
    let mut cyan = 0u32;
    let mut black = 0u32;
    let mut gray = 0u32;
    let mut white = 0u32;

    let mut y = y0;
    while y < y1 {
        let row_off = y.saturating_mul(SCREEN_WIDTH);
        let mut x = x0;
        while x < x1 {
            if let Some(&px) = rgb332.get(row_off.saturating_add(x)) {
                let (r, g, b) = rgb332_to_rgb(px);
                match classify_rgb(r, g, b) {
                    PenColor::Yellow => yellow = yellow.saturating_add(1),
                    PenColor::Red => red = red.saturating_add(1),
                    PenColor::Blue => blue = blue.saturating_add(1),
                    PenColor::Green => green = green.saturating_add(1),
                    PenColor::Magenta => magenta = magenta.saturating_add(1),
                    PenColor::Cyan => cyan = cyan.saturating_add(1),
                    PenColor::Black => black = black.saturating_add(1),
                    PenColor::Gray => gray = gray.saturating_add(1),
                    PenColor::White => white = white.saturating_add(1),
                    PenColor::Other | PenColor::Unknown => {}
                }
            }
            x += 1;
        }
        y += 1;
    }

    let candidates = [
        (PenColor::Yellow, yellow),
        (PenColor::Red, red),
        (PenColor::Blue, blue),
        (PenColor::Green, green),
        (PenColor::Magenta, magenta),
        (PenColor::Cyan, cyan),
    ];
    let mut best_color = PenColor::Unknown;
    let mut best_cnt = 0u32;
    for &(color, cnt) in &candidates {
        if cnt > best_cnt {
            best_cnt = cnt;
            best_color = color;
        }
    }
    if best_cnt >= 12 {
        return best_color;
    }
    if let Some(wmin) = white_min {
        if white >= wmin && white > black && white > gray {
            return PenColor::White;
        }
    }
    if gray >= gray_min && gray > black {
        return PenColor::Gray;
    }
    PenColor::Black
}

const BRUSH_TEMPLATES: [(PenBrush, [u16; 20]); 9] = [
    (
        PenBrush::Ballpoint,
        [
            0x03c0, 0x03c0, 0x03c0, 0x0ff0, 0x0870, 0x1818, 0x1008, 0x300c, 0x2004, 0x6006,
            0x4002, 0xc003, 0xc003, 0xc003, 0xffff, 0x800f, 0x8007, 0x8003, 0x8001, 0x8001,
        ],
    ),
    (
        PenBrush::Fineliner,
        [
            0x0180, 0x0180, 0x0180, 0x0180, 0x0180, 0x1ff8, 0x1078, 0x1038, 0x1018, 0x1008,
            0x300c, 0xffff, 0x800f, 0x8007, 0x8003, 0x8001, 0x8001, 0x8001, 0x8001, 0x8001,
        ],
    ),
    (
        PenBrush::Highlighter,
        [
            0x00e0, 0x01e0, 0x07e0, 0x07e0, 0x07e0, 0x07e0, 0x1ff8, 0x1078, 0x1018, 0x1008,
            0x300c, 0xffff, 0x800f, 0x8007, 0x8003, 0x8fe1, 0x8c71, 0x8831, 0x8811, 0x8811,
        ],
    ),
    (
        PenBrush::Marker,
        [
            0x0180, 0x0180, 0x03c0, 0x03c0, 0x07e0, 0x07e0, 0x07e0, 0x1ff8, 0x1078, 0x1038,
            0x1018, 0x1008, 0x3ffc, 0xe01f, 0x8007, 0x8003, 0x8001, 0x8001, 0x8001, 0x8001,
        ],
    ),
    (
        PenBrush::Pencil,
        [
            0x0180, 0x03c0, 0x03c0, 0x07e0, 0x0ff0, 0x1818, 0x1008, 0x300c, 0x6006, 0xc003,
            0xc003, 0xffff, 0x8f8f, 0x8387, 0x8383, 0x8181, 0x8181, 0x8181, 0x8181, 0x8181,
        ],
    ),
    (
        PenBrush::MechanicalPencil,
        [
            0x0180, 0x0180, 0x0180, 0x03c0, 0x03c0, 0x0240, 0x0240, 0x0240, 0x0240, 0x07e0,
            0x0ef0, 0x1c38, 0x381c, 0x700e, 0xe007, 0xc003, 0xffff, 0x8787, 0x8183, 0x8181,
        ],
    ),
    (
        PenBrush::Paintbrush,
        [
            0x0100, 0x0180, 0x0380, 0x07c0, 0x0fe0, 0x0ff0, 0x0ff0, 0x0ff0, 0x0ff0, 0x0ff0,
            0x0ff0, 0x07f0, 0x07e0, 0x0ff0, 0x0870, 0x1838, 0x1818, 0x7ffe, 0x400e, 0x4006,
        ],
    ),
    (
        PenBrush::Calligraphy,
        [
            0x03c0, 0x07e0, 0x05a0, 0x0db0, 0x0990, 0x1998, 0x1188, 0x318c, 0x63c6, 0x63c6,
            0x63c6, 0x23c4, 0x300c, 0x1008, 0x1818, 0x1c38, 0x3ffc, 0x301c, 0x200c, 0x200c,
        ],
    ),
    (
        PenBrush::Shader,
        [
            0x0180, 0x0180, 0x03c0, 0x03c0, 0x03c0, 0x03c0, 0x03c0, 0x07e0, 0x07e0, 0x07e0,
            0x07e0, 0x1ff8, 0x1078, 0x1038, 0x1018, 0x1818, 0x7ffe, 0xc003, 0x8001, 0x8001,
        ],
    ),
];

fn detect_brush(src: LumaSource<'_>, x0: usize, y0: usize, inverted: bool) -> PenBrush {
    let mut obs = [0u16; 20];
    let mut dy = 0usize;
    while dy < 20 {
        let row_off = y0.saturating_add(dy).saturating_mul(SCREEN_WIDTH);
        let mut bits = 0u16;
        let mut dx = 0usize;
        while dx < 16 {
            let v = src.luma_at(row_off.saturating_add(x0.saturating_add(dx))).unwrap_or(255);
            let is_fg = if inverted { v > 128 } else { v < 128 };
            if is_fg {
                bits |= 1u16 << dx;
            }
            dx += 1;
        }
        if let Some(slot) = obs.get_mut(dy) {
            *slot = bits;
        }
        dy += 1;
    }

    let mut best_brush = PenBrush::Unknown;
    let mut best_dist = 65u32;
    for &(brush, ref tmpl) in &BRUSH_TEMPLATES {
        let mut dist = 0u32;
        for (&a, &b) in obs.iter().zip(tmpl.iter()) {
            dist = dist.saturating_add((a ^ b).count_ones());
        }
        if dist < best_dist {
            best_dist = dist;
            best_brush = brush;
        }
    }
    best_brush
}

fn detect_bottom_drawer_open(src: LumaSource<'_>) -> bool {
    // Every bottom-docked popover/drawer renders a crisp >= 120px horizontal
    // bottom border in y=1018..1024 AND two vertical side borders in y=940..1020.
    let mut best_run = 0u32;
    let mut y = 1018usize;
    while y < 1024 {
        let row_off = y.saturating_mul(SCREEN_WIDTH);
        let mut run = 0u32;
        let mut x = 56usize;
        while x < 720 {
            if src.luma_at(row_off.saturating_add(x)).unwrap_or(255) < 160 {
                run = run.saturating_add(1);
                if run > best_run {
                    best_run = run;
                }
            } else {
                run = 0;
            }
            x += 1;
        }
        y += 1;
    }
    if best_run < 120 {
        return false;
    }

    let mut v_cols = 0u32;
    let mut x = 56usize;
    while x < 720 {
        let mut dark = 0u32;
        let mut y = 940usize;
        while y < 1020 {
            if src
                .luma_at(y.saturating_mul(SCREEN_WIDTH).saturating_add(x))
                .unwrap_or(255)
                < 160
            {
                dark = dark.saturating_add(1);
            }
            y += 1;
        }
        if dark >= 65 {
            v_cols = v_cols.saturating_add(1);
            if v_cols >= 2 {
                return true;
            }
        }
        x += 1;
    }
    false
}

/// Deterministically classifies an `810x1080` grayscale (+ optional `RGB332`)
/// Paper Pro framebuffer into [`UiState`].
#[must_use]
pub fn observe_screen(gray: &[u8], rgb332: Option<&[u8]>) -> UiState {
    observe_luma_source(LumaSource::Gray(gray), rgb332)
}

/// Zero-allocation, ROI-only classifier directly on an `810x1080` `RGB332`
/// framebuffer (converts only the ~1.5% of pixels inside UI regions).
#[must_use]
pub fn observe_rgb332_screen(rgb332: &[u8]) -> UiState {
    observe_luma_source(LumaSource::Rgb332(rgb332), Some(rgb332))
}

fn observe_luma_source(src: LumaSource<'_>, rgb332: Option<&[u8]>) -> UiState {
    let expected_len = SCREEN_WIDTH * SCREEN_HEIGHT;
    if src.len() != expected_len {
        return UiState::OffNotebook;
    }
    let rgb = match rgb332 {
        Some(buf) if buf.len() == expected_len => Some(buf),
        _ => None,
    };

    // 1. Notebook detection: top-right close X badge OR bottom-left collapsed circle toggle.
    let top_right = region_bps(src, 768, 12, 800, 44, 0, 179);
    let top_right_adj = region_bps(src, 700, 12, 760, 44, 0, 179);
    let has_top_right_x = (900..=1600).contains(&top_right) && top_right_adj < 100;

    let bl_circle = region_bps(src, 16, 1036, 44, 1066, 0, 179);
    let bl_adj = region_bps(src, 48, 1024, 160, 1080, 0, 179);
    let has_bottom_collapsed_circle = (1000..=1800).contains(&bl_circle) && bl_adj < 100;

    if !has_top_right_x && !has_bottom_collapsed_circle {
        return UiState::OffNotebook;
    }

    // 2. Toolbar dock detection.
    let right_dark = region_bps(src, 756, 60, 810, 480, 0, 179);
    let bottom_dark = region_bps(src, 56, 1024, 510, 1080, 0, 179);
    let toolbar_dock = if right_dark > 500 {
        ToolbarDock::Right
    } else if bottom_dark > 500 {
        ToolbarDock::Bottom
    } else {
        ToolbarDock::None
    };
    let toolbar_open = !matches!(toolbar_dock, ToolbarDock::None);

    // 3. Zoom pill detection (top-center badge).
    let zoom_dark = region_bps(src, 370, 10, 445, 44, 0, 179);
    let zoomed = zoom_dark > 200;

    // 4. Active tool, pen colors, brush icons, and drawer occlusion.
    let mut active_tool = ActiveTool::Unknown;
    let mut pen1_color = PenColor::Unknown;
    let mut pen2_color = PenColor::Unknown;
    let mut pen1_brush = PenBrush::Unknown;
    let mut pen2_brush = PenBrush::Unknown;
    let mut drawer_open = false;

    match toolbar_dock {
        ToolbarDock::Right => {
            for &(tool, sy0, sy1) in &RIGHT_SLOTS {
                if region_mean_luma(src, 758, sy0 + 4, 808, sy1 - 4) < 100 {
                    active_tool = tool;
                    break;
                }
            }
            let pen1_inv = region_mean_luma(src, 758, 60, 808, 108) < 100;
            let pen2_inv = region_mean_luma(src, 758, 116, 808, 164) < 100;
            pen1_brush = detect_brush(src, 776, 74, pen1_inv);
            pen2_brush = detect_brush(src, 776, 130, pen2_inv);
            if let Some(rgb_buf) = rgb {
                pen1_color = detect_pen_color_box(rgb_buf, 756, 56, 778, 84, 35, None);
                pen2_color = detect_pen_color_box(rgb_buf, 756, 112, 778, 140, 35, None);
            }
        }
        ToolbarDock::Bottom => {
            for &(tool, sx0, sx1) in &BOTTOM_SLOTS {
                if region_mean_luma(src, sx0 + 4, 1026, sx1 - 4, 1078) < 100 {
                    active_tool = tool;
                    break;
                }
            }
            let pen1_inv = region_mean_luma(src, 62, 1026, 110, 1078) < 100;
            let pen2_inv = region_mean_luma(src, 118, 1026, 166, 1078) < 100;
            pen1_brush = detect_brush(src, 78, 1042, pen1_inv);
            pen2_brush = detect_brush(src, 134, 1042, pen2_inv);
            if let Some(rgb_buf) = rgb {
                // Exact 10x10 interior of each pen color indicator dot.
                pen1_color = detect_pen_color_box(rgb_buf, 98, 1030, 108, 1040, 50, Some(50));
                pen2_color = detect_pen_color_box(rgb_buf, 154, 1030, 164, 1040, 50, Some(50));
            }
            drawer_open = detect_bottom_drawer_open(src);
        }
        ToolbarDock::None => {}
    }

    // 5. Writable canvas bounds.
    let mut x0: usize = 20;
    let y0: usize = if toolbar_open || zoomed { 56 } else { 20 };
    let mut x1: usize = if matches!(toolbar_dock, ToolbarDock::Right) {
        748
    } else {
        790
    };
    let y1: usize = if matches!(toolbar_dock, ToolbarDock::Bottom) {
        1016
    } else {
        SCREEN_HEIGHT - 20
    };

    if zoomed {
        let mid_y0 = 120usize;
        let mid_y1 = SCREEN_HEIGHT - 120;
        while x0 + 80 < x1 {
            if region_bps(src, x0, mid_y0, x0 + 8, mid_y1, 180, 245) > 1500 {
                x0 += 8;
            } else {
                break;
            }
        }
        while x1 - 80 > x0 {
            if region_bps(src, x1 - 8, mid_y0, x1, mid_y1, 180, 245) > 1500 {
                x1 -= 8;
            } else {
                break;
            }
        }
    }

    UiState::OnNotebook(NotebookState {
        toolbar_open,
        toolbar_dock,
        zoomed,
        drawer_open,
        active_tool,
        pen1_color,
        pen2_color,
        pen1_brush,
        pen2_brush,
        writable_rect: WritableRect {
            x0: x0 as u16,
            y0: y0 as u16,
            x1: x1 as u16,
            y1: y1 as u16,
        },
    })
}
