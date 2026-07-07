//! Shared `#[cfg(test)]` fakes for the app-layer dispatch tests (bridge, runtime, server).
//!
//! The single canonical definition of the three shared fakes used by those tests. The `sent` fields
//! are `pub(crate)` so callers can assert on captured content directly (e.g. `telegram.sent.lock()`).
//!
//! NOTE: `startup.rs` intentionally keeps its OWN stateless `FakeTelegramSender` (a unit struct that
//! does not record sends) because its bootstrap tests exercise a different concern — do not migrate
//! it to these recording fakes.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::delivery::{OneBotDeliveryError, OneBotSender, TelegramDeliveryError, TelegramSender};
use crate::domain::{
    RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderItem, TelegramChatRef,
    TelegramDeliveryTarget, TelegramMessageRef,
};
use crate::pipelines::{
    ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramResolveError,
};

#[derive(Clone)]
pub(crate) struct FakeArchiveTopicCreator;

impl ArchiveTopicCreator for FakeArchiveTopicCreator {
    fn create_archive_topic(
        &self,
        _request: CreateArchiveTopicRequest,
    ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async { Ok(88) })
    }

    fn edit_archive_topic_title(
        &self,
        _archive_chat_id: i64,
        _topic_id: i32,
        _title: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeTelegramSender {
    pub(crate) sent: Arc<Mutex<Vec<String>>>,
}

impl TelegramSender for FakeTelegramSender {
    fn send<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        item: &'a RenderItem<crate::domain::TelegramRenderMessage>,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>
    {
        let this = self.clone();
        let content = item.target.content.clone();
        let chat_id = target.chat_id;
        Box::pin(async move {
            this.sent.lock().unwrap().push(content);
            Ok(TelegramMessageRef {
                chat: TelegramChatRef { chat_id },
                msg_id: 900,
            })
        })
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeOneBotSender {
    pub(crate) sent: Arc<Mutex<Vec<String>>>,
}

impl OneBotSender for FakeOneBotSender {
    fn send<'a>(
        &'a self,
        target: &'a RemoteDeliveryTarget,
        item: &'a RenderItem<crate::domain::OneBotRenderMessage>,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>> + Send + 'a>,
    > {
        let this = self.clone();
        let content = item.target.content.clone();
        let remote_chat_id = target.remote_chat_id;
        Box::pin(async move {
            this.sent.lock().unwrap().push(content);
            Ok(RemoteResolvedMessageRef {
                remote_chat_id,
                msg_id: "r900".to_owned(),
            })
        })
    }
}
