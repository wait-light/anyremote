//! Platform-neutral client orchestration, input/IME/viewport state machines,
//! bounded frame routing, and OS adapter traits for AnyRemote.

pub mod attachment_switch;
pub mod commands;
pub mod core;
pub mod desktop_resume;
pub mod directory_projection;
pub mod drag;
pub mod frame_queue;
pub mod gesture;
pub mod hit_test;
pub mod ime;
pub mod input_bridge;
pub mod input_gate;
pub mod input_state;
pub mod mapping;
pub mod platform;
pub mod related_windows;
pub mod viewport;
pub mod viewport_state;
pub mod window_catalog;

#[cfg(test)]
pub(crate) mod test_support;
