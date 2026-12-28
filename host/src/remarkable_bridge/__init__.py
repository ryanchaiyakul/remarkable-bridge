"""Minimal, expressive programmatic bridge for reMarkable Paper Pro."""

from remarkable_bridge.bridge import Bridge, BridgeConfig, BridgeError
from remarkable_bridge.canvas import Canvas, find_empty_rect
from remarkable_bridge.protocol import (
    AckStatus,
    DeviceErrorCode,
    DeviceErrorEvent,
    DrawTool,
    PenStateEvent,
    PenStateKind,
    Point,
    ReadyEvent,
    RmFileEvent,
    SCREEN_HEIGHT,
    SCREEN_WIDTH,
    ScreenFrameEvent,
    UiStateEvent,
)

__all__ = [
    "AckStatus",
    "Bridge",
    "BridgeConfig",
    "BridgeError",
    "Canvas",
    "DeviceErrorCode",
    "DeviceErrorEvent",
    "DrawTool",
    "PenStateEvent",
    "PenStateKind",
    "Point",
    "ReadyEvent",
    "RmFileEvent",
    "SCREEN_HEIGHT",
    "SCREEN_WIDTH",
    "ScreenFrameEvent",
    "UiStateEvent",
    "find_empty_rect",
]
