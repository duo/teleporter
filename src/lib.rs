//! TelePorter: a bidirectional message bridge between Telegram and remote IM platforms
//! (QQ, WeChat, etc.) via the OneBot protocol.

// `pub` items in a lib crate are exempt from dead_code; this at least flags pub items
// that aren't actually exported through the module tree.
#![warn(unreachable_pub)]

pub mod adapters;
pub mod app;
pub mod background;
pub mod delivery;
pub mod domain;
pub mod pipelines;
pub mod render;
pub mod routing;
pub mod services;
pub mod store;
