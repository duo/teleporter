//! Renderers that transform domain messages into platform-specific send plans
//! (Telegram API calls or OneBot message segments).

pub mod onebot;
pub mod telegram;

pub use onebot::{OneBotRenderError, OneBotRenderer};
pub use telegram::{TelegramRenderError, TelegramRenderer};
