//! Shared types for TheKVM: event model, config, screen layout.

pub mod config;
pub mod event;
pub mod kind;
pub mod layout;

pub use config::{Config, EdgeMode, Mode, TransportProtocol, MAX_DEVICE_NAME_BYTES};
pub use event::{HidUsage, InputEvent, InputPacket, InputState, KeyEvent, MouseButton, WheelDelta};
pub use kind::ClientKind;
pub use layout::{
    clamp_step, edge_overflow, reciprocal_peer_side, ClampReason, ClampStamp, DoubleEdgeStyle,
    Edge, EdgeHandoff, EdgeRouter, Layout, ResyncReset, RoutedEvent, Screen, ScreenId,
    EDGE_PUSH_PX, ENTRY_INSET_PX, FIRST_PEER_SCREEN_ID, PHANTOM_START_GUARD_PX, SELF_SCREEN_ID,
};
