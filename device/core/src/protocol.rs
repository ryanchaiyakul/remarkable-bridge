//! Wire protocol framing, streaming push-decoder, and message encoders.
//!
//! All multi-byte integers are little-endian. See `docs/device-daemon.md`.

use crate::ui_fsm::{ActiveTool, NotebookState, PenColor, ToolbarDock, UiState, UiStatus};

/// 4-byte ASCII handshake magic prefix emitted before the `READY` frame.
pub const MAGIC: [u8; 4] = *b"RMB1";

/// Current wire protocol version.
pub const PROTO_VERSION: u8 = 1;

/// Fixed binary frame header size: `type (u8) + seq (u32 le) + len (u32 le)`.
pub const HEADER_SIZE: usize = 9;

/// Maximum permitted payload size in bytes (4 MiB).
pub const MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// Maximum number of strokes in a single `DRAW_STROKES` batch.
pub const MAX_STROKES: usize = 512;

/// Maximum total points across all strokes in a single `DRAW_STROKES` batch.
pub const MAX_POINTS: usize = 4096;

/// Wire size of a single `Point` in bytes.
pub const POINT_WIRE_SIZE: usize = 10;

/// `READY` flags bit 0: virtual stylus (`--allow-write`) is enabled.
pub const READY_FLAG_ALLOW_WRITE: u8 = 0x01;
/// `READY` flags bit 1: on-demand screen capture (`--allow-screen`) is enabled.
pub const READY_FLAG_ALLOW_SCREEN: u8 = 0x02;

/// Screen capture pixel format 1: 8-bit grayscale `(count: u8, value: u8)` RLE.
pub const SCREEN_FMT_GRAY8_RLE: u8 = 1;
/// Screen capture pixel format 2: 8-bit RGB332 `(count: u8, value: u8)` RLE.
pub const SCREEN_FMT_RGB332_RLE: u8 = 2;

// Device -> Host message types
pub const MSG_READY: u8 = 0x01;
pub const MSG_PEN_STATE: u8 = 0x02;
pub const MSG_RM_FILE: u8 = 0x03;
pub const MSG_ACK: u8 = 0x04;
pub const MSG_PONG: u8 = 0x05;
pub const MSG_DEVICE_ERROR: u8 = 0x06;
pub const MSG_SCREEN_FRAME: u8 = 0x07;
pub const MSG_UI_STATE: u8 = 0x08;

/// Fixed payload size of `MSG_UI_STATE` in bytes.
pub const UI_STATE_PAYLOAD_SIZE: usize = 16;

// Host -> Device message types
pub const MSG_PING: u8 = 0x10;
pub const MSG_DRAW_STROKES: u8 = 0x11;
pub const MSG_ABORT: u8 = 0x12;
pub const MSG_CAPTURE_SCREEN: u8 = 0x13;

/// Physical/virtual stylus state reported via `PEN_STATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PenStateKind {
    Idle = 0,
    Active = 1,
    Yielded = 2,
}

/// Command acknowledgement status reported via `ACK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AckStatus {
    Ok = 0,
    Busy = 1,
    Yielded = 2,
    Aborted = 3,
    ReadOnly = 4,
    BadPayload = 5,
    UnknownType = 6,
}

/// Fatal or asynchronous device error code reported via `DEVICE_ERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DeviceErrorCode {
    FrameTooLarge = 1,
    FileTooLarge = 2,
    InotifyOverflow = 3,
    AlreadyRunning = 4,
}

/// Virtual stylus tool selected in `DRAW_STROKES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DrawTool {
    Pen = 0,
    Rubber = 1,
}

impl DrawTool {
    #[must_use]
    pub const fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Pen),
            1 => Some(Self::Rubber),
            _ => None,
        }
    }
}

/// A single stylus sample point in `DRAW_STROKES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
    pub tilt_x: i16,
    pub tilt_y: i16,
}

/// Error returned when parsing a `DRAW_STROKES` payload fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadBatchPayload;

/// Fixed-capacity decoded `DRAW_STROKES` batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrokeBatch<const MAX_S: usize, const MAX_P: usize> {
    pub tool: DrawTool,
    pub delay_us: u16,
    pub stroke_count: u16,
    pub stroke_lens: [u16; MAX_S],
    pub point_count: u16,
    pub points: [Point; MAX_P],
}

impl<const MAX_S: usize, const MAX_P: usize> StrokeBatch<MAX_S, MAX_P> {
    /// Creates an empty batch suitable for static / heap-box initialization.
    #[must_use]
    pub const fn new_empty() -> Self {
        Self {
            tool: DrawTool::Pen,
            delay_us: 0,
            stroke_count: 0,
            stroke_lens: [0; MAX_S],
            point_count: 0,
            points: [Point {
                x: 0,
                y: 0,
                pressure: 0,
                tilt_x: 0,
                tilt_y: 0,
            }; MAX_P],
        }
    }

    /// Parses a `DRAW_STROKES` payload into `self` without heap allocation.
    ///
    /// Wire layout:
    /// `[u8 tool][u16 le delay_us][u16 le stroke_count][stroke_count * Stroke]`
    /// where `Stroke = [u16 le point_count][point_count * Point]`.
    pub fn parse_from_payload(&mut self, payload: &[u8]) -> Result<(), BadBatchPayload> {
        let mut cursor = Cursor::new(payload);
        let [tool_raw, d0, d1, sc0, sc1] = cursor.read_array::<5>()?;
        let tool = DrawTool::from_u8(tool_raw).ok_or(BadBatchPayload)?;
        let delay_us = u16::from_le_bytes([d0, d1]);
        let stroke_count = u16::from_le_bytes([sc0, sc1]);

        let stroke_count_usize = usize::from(stroke_count);
        if stroke_count_usize == 0 || stroke_count_usize > MAX_S {
            return Err(BadBatchPayload);
        }

        let mut total_points: usize = 0;

        for s_idx in 0..stroke_count_usize {
            let [pc0, pc1] = cursor.read_array::<2>()?;
            let pt_count = u16::from_le_bytes([pc0, pc1]);
            let pt_count_usize = usize::from(pt_count);
            if pt_count_usize == 0 {
                return Err(BadBatchPayload);
            }

            let new_total = total_points
                .checked_add(pt_count_usize)
                .ok_or(BadBatchPayload)?;
            if new_total > MAX_P {
                return Err(BadBatchPayload);
            }

            let len_slot = self.stroke_lens.get_mut(s_idx).ok_or(BadBatchPayload)?;
            *len_slot = pt_count;

            for offset in 0..pt_count_usize {
                // Single bounds check per 10-byte Point.
                let [x0, x1, y0, y1, p0, p1, tx0, tx1, ty0, ty1] =
                    cursor.read_array::<POINT_WIRE_SIZE>()?;
                let p_idx = total_points.checked_add(offset).ok_or(BadBatchPayload)?;
                let pt_slot = self.points.get_mut(p_idx).ok_or(BadBatchPayload)?;
                *pt_slot = Point {
                    x: u16::from_le_bytes([x0, x1]),
                    y: u16::from_le_bytes([y0, y1]),
                    pressure: u16::from_le_bytes([p0, p1]),
                    tilt_x: i16::from_le_bytes([tx0, tx1]),
                    tilt_y: i16::from_le_bytes([ty0, ty1]),
                };
            }

            total_points = new_total;
        }

        if !cursor.is_empty() {
            return Err(BadBatchPayload);
        }

        self.tool = tool;
        self.delay_us = delay_us;
        self.stroke_count = stroke_count;
        self.point_count = u16::try_from(total_points).map_err(|_| BadBatchPayload)?;
        Ok(())
    }

    /// Returns the point count for stroke `stroke_idx`.
    #[must_use]
    pub fn stroke_len(&self, stroke_idx: usize) -> Option<u16> {
        (stroke_idx < usize::from(self.stroke_count))
            .then(|| self.stroke_lens.get(stroke_idx).copied())
            .flatten()
    }

    /// Returns the flat point at `flat_idx`.
    #[must_use]
    pub fn point(&self, flat_idx: usize) -> Option<Point> {
        (flat_idx < usize::from(self.point_count))
            .then(|| self.points.get(flat_idx).copied())
            .flatten()
    }
}

/// Decoded frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub msg_type: u8,
    pub seq: u32,
    pub len: u32,
}

/// Device-to-host message to be serialized onto stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceMessage<'a> {
    Ready { proto_version: u8, flags: u8 },
    PenState(PenStateKind),
    RmFile { rel_path: &'a [u8], data: &'a [u8] },
    Ack { seq: u32, status: AckStatus },
    Pong { seq: u32 },
    DeviceError(DeviceErrorCode),
    ScreenFrame {
        seq: u32,
        width: u16,
        height: u16,
        format: u8,
        data: &'a [u8],
    },
    UiState {
        status: UiStatus,
        can_draw: bool,
    },
}

/// Classified host-to-device frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFrame<'a> {
    Ping { seq: u32 },
    DrawStrokes { seq: u32, payload: &'a [u8] },
    Abort { seq: u32 },
    CaptureScreen { seq: u32, format: u8 },
}

/// Semantic classification error for a well-framed host message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFrameError {
    UnknownType { seq: u32, msg_type: u8 },
    BadPayload { seq: u32 },
}

/// Fatal framing error returned by [`FrameDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramingError {
    FrameTooLarge { len: u32 },
}

/// Error returned when encoding a frame into a caller-supplied buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    BufferTooSmall,
    PayloadTooLarge,
}

/// Classifies a complete raw frame (header + payload slice) into a [`HostFrame`].
pub fn classify_host_frame(
    header: FrameHeader,
    payload: &[u8],
) -> Result<HostFrame<'_>, HostFrameError> {
    if header.seq == 0 {
        return Err(HostFrameError::BadPayload { seq: 0 });
    }
    match header.msg_type {
        MSG_PING if payload.is_empty() => Ok(HostFrame::Ping { seq: header.seq }),
        MSG_ABORT if payload.is_empty() => Ok(HostFrame::Abort { seq: header.seq }),
        MSG_CAPTURE_SCREEN => match payload {
            [] => Ok(HostFrame::CaptureScreen {
                seq: header.seq,
                format: SCREEN_FMT_GRAY8_RLE,
            }),
            [fmt @ (SCREEN_FMT_GRAY8_RLE | SCREEN_FMT_RGB332_RLE)] => {
                Ok(HostFrame::CaptureScreen {
                    seq: header.seq,
                    format: *fmt,
                })
            }
            _ => Err(HostFrameError::BadPayload { seq: header.seq }),
        },
        MSG_PING | MSG_ABORT => Err(HostFrameError::BadPayload { seq: header.seq }),
        MSG_DRAW_STROKES => Ok(HostFrame::DrawStrokes {
            seq: header.seq,
            payload,
        }),
        msg_type => Err(HostFrameError::UnknownType {
            seq: header.seq,
            msg_type,
        }),
    }
}

/// Result of pushing bytes into [`FrameDecoder::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResult {
    NeedMore { consumed: usize },
    FrameReady { consumed: usize, header: FrameHeader },
}

/// Zero-allocation streaming push-decoder for binary frames.
#[derive(Debug, Clone)]
pub struct FrameDecoder {
    header_buf: [u8; HEADER_SIZE],
    header_pos: usize,
    active_header: Option<FrameHeader>,
    payload_pos: usize,
}

impl FrameDecoder {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            header_buf: [0; HEADER_SIZE],
            header_pos: 0,
            active_header: None,
            payload_pos: 0,
        }
    }

    pub fn reset(&mut self) {
        self.header_pos = 0;
        self.active_header = None;
        self.payload_pos = 0;
    }

    /// Consumes bytes from `input` until at most one frame completes.
    pub fn push(
        &mut self,
        input: &[u8],
        payload_buf: &mut [u8],
        max_frame_size: usize,
    ) -> Result<PushResult, FramingError> {
        let mut consumed: usize = 0;
        let effective_max = max_frame_size.min(payload_buf.len());

        if self.active_header.is_none() {
            let take = HEADER_SIZE
                .saturating_sub(self.header_pos)
                .min(input.len());
            if take > 0 {
                if let (Some(dst), Some(src)) = (
                    self.header_buf
                        .get_mut(self.header_pos..self.header_pos.saturating_add(take)),
                    input.get(..take),
                ) {
                    dst.copy_from_slice(src);
                }
                self.header_pos = self.header_pos.saturating_add(take);
                consumed = take;
            }
            if self.header_pos < HEADER_SIZE {
                return Ok(PushResult::NeedMore { consumed });
            }

            let header = parse_header(&self.header_buf);
            let len_usize = usize::try_from(header.len).unwrap_or(usize::MAX);
            if len_usize > effective_max {
                self.reset();
                return Err(FramingError::FrameTooLarge { len: header.len });
            }
            if len_usize == 0 {
                self.reset();
                return Ok(PushResult::FrameReady { consumed, header });
            }

            self.active_header = Some(header);
            self.payload_pos = 0;
        }

        let Some(header) = self.active_header else {
            return Ok(PushResult::NeedMore { consumed });
        };

        let target_len = usize::try_from(header.len).unwrap_or(usize::MAX);
        let take = target_len
            .saturating_sub(self.payload_pos)
            .min(input.len().saturating_sub(consumed));

        if take > 0 {
            if let (Some(dst), Some(src)) = (
                payload_buf.get_mut(self.payload_pos..self.payload_pos.saturating_add(take)),
                input.get(consumed..consumed.saturating_add(take)),
            ) {
                dst.copy_from_slice(src);
            }
            self.payload_pos = self.payload_pos.saturating_add(take);
            consumed = consumed.saturating_add(take);
        }

        if self.payload_pos >= target_len {
            self.reset();
            Ok(PushResult::FrameReady { consumed, header })
        } else {
            Ok(PushResult::NeedMore { consumed })
        }
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses a 9-byte frame header array.
#[must_use]
pub const fn parse_header(buf: &[u8; HEADER_SIZE]) -> FrameHeader {
    let &[msg_type, s0, s1, s2, s3, l0, l1, l2, l3] = buf;
    FrameHeader {
        msg_type,
        seq: u32::from_le_bytes([s0, s1, s2, s3]),
        len: u32::from_le_bytes([l0, l1, l2, l3]),
    }
}

#[inline]
const fn build_header(msg_type: u8, seq: u32, len: u32) -> [u8; HEADER_SIZE] {
    let [s0, s1, s2, s3] = seq.to_le_bytes();
    let [l0, l1, l2, l3] = len.to_le_bytes();
    [msg_type, s0, s1, s2, s3, l0, l1, l2, l3]
}

/// Encodes a raw frame header + payload into `out`, returning total bytes written.
pub fn encode_raw_frame(
    msg_type: u8,
    seq: u32,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(EncodeError::PayloadTooLarge);
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| EncodeError::PayloadTooLarge)?;
    let total = HEADER_SIZE
        .checked_add(payload.len())
        .ok_or(EncodeError::PayloadTooLarge)?;

    out.get_mut(0..HEADER_SIZE)
        .ok_or(EncodeError::BufferTooSmall)?
        .copy_from_slice(&build_header(msg_type, seq, len_u32));

    if !payload.is_empty() {
        out.get_mut(HEADER_SIZE..total)
            .ok_or(EncodeError::BufferTooSmall)?
            .copy_from_slice(payload);
    }
    Ok(total)
}

/// Encodes a [`DeviceMessage`] into `out`, returning total bytes written.
pub fn encode_device_message(
    msg: &DeviceMessage<'_>,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    match *msg {
        DeviceMessage::Ready {
            proto_version,
            flags,
        } => encode_raw_frame(MSG_READY, 0, &[proto_version, flags], out),
        DeviceMessage::PenState(state) => encode_raw_frame(MSG_PEN_STATE, 0, &[state as u8], out),
        DeviceMessage::Ack { seq, status } => encode_raw_frame(MSG_ACK, seq, &[status as u8], out),
        DeviceMessage::Pong { seq } => encode_raw_frame(MSG_PONG, seq, &[], out),
        DeviceMessage::DeviceError(code) => {
            encode_raw_frame(MSG_DEVICE_ERROR, 0, &[code as u8], out)
        }
        DeviceMessage::UiState { status, can_draw } => {
            let payload = encode_ui_state_payload(status, can_draw);
            encode_raw_frame(MSG_UI_STATE, 0, &payload, out)
        }
        DeviceMessage::ScreenFrame {
            seq,
            width,
            height,
            format,
            data,
        } => {
            let payload_len = 5usize
                .checked_add(data.len())
                .ok_or(EncodeError::PayloadTooLarge)?;
            if payload_len > MAX_FRAME_SIZE {
                return Err(EncodeError::PayloadTooLarge);
            }
            let len_u32 = u32::try_from(payload_len).map_err(|_| EncodeError::PayloadTooLarge)?;
            let total = HEADER_SIZE
                .checked_add(payload_len)
                .ok_or(EncodeError::PayloadTooLarge)?;
            let [w0, w1] = width.to_le_bytes();
            let [h0, h1] = height.to_le_bytes();

            out.get_mut(0..HEADER_SIZE)
                .ok_or(EncodeError::BufferTooSmall)?
                .copy_from_slice(&build_header(MSG_SCREEN_FRAME, seq, len_u32));
            out.get_mut(HEADER_SIZE..HEADER_SIZE + 5)
                .ok_or(EncodeError::BufferTooSmall)?
                .copy_from_slice(&[w0, w1, h0, h1, format]);
            if !data.is_empty() {
                out.get_mut(HEADER_SIZE + 5..total)
                    .ok_or(EncodeError::BufferTooSmall)?
                    .copy_from_slice(data);
            }
            Ok(total)
        }
        DeviceMessage::RmFile { rel_path, data } => {
            let path_len_u16 =
                u16::try_from(rel_path.len()).map_err(|_| EncodeError::PayloadTooLarge)?;
            let payload_len = 2usize
                .checked_add(rel_path.len())
                .and_then(|v| v.checked_add(data.len()))
                .ok_or(EncodeError::PayloadTooLarge)?;
            if payload_len > MAX_FRAME_SIZE {
                return Err(EncodeError::PayloadTooLarge);
            }
            let len_u32 = u32::try_from(payload_len).map_err(|_| EncodeError::PayloadTooLarge)?;
            let total = HEADER_SIZE
                .checked_add(payload_len)
                .ok_or(EncodeError::PayloadTooLarge)?;
            let path_end = HEADER_SIZE
                .checked_add(2)
                .and_then(|v| v.checked_add(rel_path.len()))
                .ok_or(EncodeError::PayloadTooLarge)?;

            out.get_mut(0..HEADER_SIZE)
                .ok_or(EncodeError::BufferTooSmall)?
                .copy_from_slice(&build_header(MSG_RM_FILE, 0, len_u32));
            out.get_mut(HEADER_SIZE..HEADER_SIZE + 2)
                .ok_or(EncodeError::BufferTooSmall)?
                .copy_from_slice(&path_len_u16.to_le_bytes());
            if !rel_path.is_empty() {
                out.get_mut(HEADER_SIZE + 2..path_end)
                    .ok_or(EncodeError::BufferTooSmall)?
                    .copy_from_slice(rel_path);
            }
            if !data.is_empty() {
                out.get_mut(path_end..total)
                    .ok_or(EncodeError::BufferTooSmall)?
                    .copy_from_slice(data);
            }
            Ok(total)
        }
    }
}

/// Encodes a [`UiStatus`] + `can_draw` flag into the fixed 16-byte `MSG_UI_STATE` payload.
#[must_use]
pub const fn encode_ui_state_payload(
    status: UiStatus,
    can_draw: bool,
) -> [u8; UI_STATE_PAYLOAD_SIZE] {
    let (status_kind, maybe_state) = match status {
        UiStatus::Unknown => (0u8, None),
        UiStatus::Stale(last) => (1u8, last),
        UiStatus::Verified(st) => (2u8, Some(st)),
    };
    let (has_state, flags, dock, tool, p1, p2, brushes, x0, y0, x1, y1) = match maybe_state {
        None => (
            0u8,
            0u8,
            ToolbarDock::None as u8,
            ActiveTool::Unknown as u8,
            PenColor::Unknown as u8,
            PenColor::Unknown as u8,
            0u8,
            0u16,
            0u16,
            0u16,
            0u16,
        ),
        Some(UiState::OffNotebook) => (
            1u8,
            0u8,
            ToolbarDock::None as u8,
            ActiveTool::Unknown as u8,
            PenColor::Unknown as u8,
            PenColor::Unknown as u8,
            0u8,
            0u16,
            0u16,
            0u16,
            0u16,
        ),
        Some(UiState::OnNotebook(NotebookState {
            toolbar_open,
            toolbar_dock,
            zoomed,
            drawer_open,
            active_tool,
            pen1_color,
            pen2_color,
            pen1_brush,
            pen2_brush,
            writable_rect,
        })) => {
            let f = (toolbar_open as u8)
                | ((zoomed as u8) << 1)
                | ((drawer_open as u8) << 2)
                | ((can_draw as u8) << 3);
            let b = ((pen1_brush as u8) & 0x0F) | (((pen2_brush as u8) & 0x0F) << 4);
            (
                2u8,
                f,
                toolbar_dock as u8,
                active_tool as u8,
                pen1_color as u8,
                pen2_color as u8,
                b,
                writable_rect.x0,
                writable_rect.y0,
                writable_rect.x1,
                writable_rect.y1,
            )
        }
    };
    let [x0_lo, x0_hi] = x0.to_le_bytes();
    let [y0_lo, y0_hi] = y0.to_le_bytes();
    let [x1_lo, x1_hi] = x1.to_le_bytes();
    let [y1_lo, y1_hi] = y1.to_le_bytes();
    [
        status_kind,
        has_state,
        flags,
        dock,
        tool,
        p1,
        p2,
        brushes,
        x0_lo,
        x0_hi,
        y0_lo,
        y0_hi,
        x1_lo,
        x1_hi,
        y1_lo,
        y1_hi,
    ]
}

/// Encodes the startup handshake: `b"RMB1"` followed by a `READY` frame.
pub fn encode_handshake(allow_write: bool, out: &mut [u8]) -> Result<usize, EncodeError> {
    encode_handshake_flags(
        u8::from(allow_write) * READY_FLAG_ALLOW_WRITE,
        out,
    )
}

/// Encodes the startup handshake with explicit `READY` capability `flags`.
pub fn encode_handshake_flags(flags: u8, out: &mut [u8]) -> Result<usize, EncodeError> {
    out.get_mut(0..MAGIC.len())
        .ok_or(EncodeError::BufferTooSmall)?
        .copy_from_slice(&MAGIC);
    let rest = out
        .get_mut(MAGIC.len()..)
        .ok_or(EncodeError::BufferTooSmall)?;
    let frame_len = encode_device_message(
        &DeviceMessage::Ready {
            proto_version: PROTO_VERSION,
            flags,
        },
        rest,
    )?;
    MAGIC
        .len()
        .checked_add(frame_len)
        .ok_or(EncodeError::PayloadTooLarge)
}

/// Encodes 8-bit grayscale pixels using `(count: u8, value: u8)` RLE (`count` in `1..=255`).
pub fn encode_rle_gray(src: &[u8], out: &mut [u8]) -> Result<usize, EncodeError> {
    let mut out_pos: usize = 0;
    let mut idx: usize = 0;

    while let Some(&val) = src.get(idx) {
        let mut run: u8 = 1;
        idx = idx.saturating_add(1);
        while run < u8::MAX {
            if src.get(idx).copied() == Some(val) {
                run = run.saturating_add(1);
                idx = idx.saturating_add(1);
            } else {
                break;
            }
        }
        let end = out_pos.checked_add(2).ok_or(EncodeError::BufferTooSmall)?;
        out.get_mut(out_pos..end)
            .ok_or(EncodeError::BufferTooSmall)?
            .copy_from_slice(&[run, val]);
        out_pos = end;
    }
    Ok(out_pos)
}

/// Decodes `(count: u8, value: u8)` RLE bytes into `out`, returning decoded byte count.
pub fn decode_rle_gray(rle: &[u8], out: &mut [u8]) -> Result<usize, EncodeError> {
    if rle.len() % 2 != 0 {
        return Err(EncodeError::PayloadTooLarge);
    }
    let mut out_pos: usize = 0;
    let mut in_pos: usize = 0;
    while let (Some(&count), Some(&val)) = (rle.get(in_pos), rle.get(in_pos.saturating_add(1))) {
        if count == 0 {
            return Err(EncodeError::PayloadTooLarge);
        }
        let end = out_pos
            .checked_add(usize::from(count))
            .ok_or(EncodeError::BufferTooSmall)?;
        let dst = out.get_mut(out_pos..end).ok_or(EncodeError::BufferTooSmall)?;
        dst.fill(val);
        out_pos = end;
        in_pos = in_pos.saturating_add(2);
    }
    Ok(out_pos)
}

/// Encodes a [`StrokeBatch`] payload into `out`, returning payload bytes written.
pub fn encode_draw_strokes_payload<const MAX_S: usize, const MAX_P: usize>(
    batch: &StrokeBatch<MAX_S, MAX_P>,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let mut pos: usize = 0;

    let write = |dst: &mut [u8], p: &mut usize, src: &[u8]| -> Result<(), EncodeError> {
        let end = p.checked_add(src.len()).ok_or(EncodeError::PayloadTooLarge)?;
        dst.get_mut(*p..end)
            .ok_or(EncodeError::BufferTooSmall)?
            .copy_from_slice(src);
        *p = end;
        Ok(())
    };

    let [d0, d1] = batch.delay_us.to_le_bytes();
    let [sc0, sc1] = batch.stroke_count.to_le_bytes();
    write(out, &mut pos, &[batch.tool as u8, d0, d1, sc0, sc1])?;

    let mut flat_idx: usize = 0;
    for s_idx in 0..usize::from(batch.stroke_count) {
        let pt_count = batch
            .stroke_lens
            .get(s_idx)
            .copied()
            .ok_or(EncodeError::PayloadTooLarge)?;
        write(out, &mut pos, &pt_count.to_le_bytes())?;
        for _ in 0..usize::from(pt_count) {
            let pt = batch
                .points
                .get(flat_idx)
                .copied()
                .ok_or(EncodeError::PayloadTooLarge)?;
            let [x0, x1] = pt.x.to_le_bytes();
            let [y0, y1] = pt.y.to_le_bytes();
            let [p0, p1] = pt.pressure.to_le_bytes();
            let [tx0, tx1] = pt.tilt_x.to_le_bytes();
            let [ty0, ty1] = pt.tilt_y.to_le_bytes();
            write(out, &mut pos, &[x0, x1, y0, y1, p0, p1, tx0, tx1, ty0, ty1])?;
            flat_idx = flat_idx
                .checked_add(1)
                .ok_or(EncodeError::PayloadTooLarge)?;
        }
    }

    Ok(pos)
}

/// Zero-copy, bounds-checked byte cursor with single-check fixed-array reads.
struct Cursor<'a> {
    rem: &'a [u8],
}

impl<'a> Cursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { rem: data }
    }

    const fn is_empty(&self) -> bool {
        self.rem.is_empty()
    }

    #[inline]
    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], BadBatchPayload> {
        let (head, tail) = self.rem.split_at_checked(N).ok_or(BadBatchPayload)?;
        let arr: [u8; N] = head.try_into().map_err(|_| BadBatchPayload)?;
        self.rem = tail;
        Ok(arr)
    }
}
