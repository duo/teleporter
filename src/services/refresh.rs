use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::profile::RemotePeerRefreshTrigger;
use crate::adapters::onebot::{OneBotEndpointRegistry, OneBotSendMsgClient};
use crate::background::BackgroundTasks;
use crate::domain::{Endpoint, RemotePeerKey};
use crate::services::{
    AvatarFetcher, AvatarRefreshOptions, AvatarRefreshReport, AvatarRefreshService,
    CustomEmojiAlertSink, CustomEmojiPublisher, CustomEmojiRefreshOptions,
    CustomEmojiRefreshReport, CustomEmojiRefreshService, OneBotProfileClient,
    OneBotProfileRefreshReport, OneBotProfileRefreshService,
};
use crate::store::{SqliteStore, StoreError};

pub const DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT: u64 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRefreshTarget {
    pub endpoint: Endpoint,
    pub display_name: Option<String>,
}

impl EndpointRefreshTarget {
    pub fn new(endpoint: Endpoint, display_name: Option<String>) -> Self {
        Self {
            endpoint,
            display_name: display_name.and_then(non_empty_owned),
        }
    }

    pub fn endpoint_only(endpoint: Endpoint) -> Self {
        Self::new(endpoint, None)
    }

    pub fn button_label(&self) -> String {
        match self.display_name.as_deref() {
            Some(display_name) => format!("{display_name} ({})", self.endpoint),
            None => self.endpoint.to_string(),
        }
    }
}

pub trait EndpointProfileRefreshRunner: Send + Sync {
    fn list_targets<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>>;

    fn refresh_endpoint<'a>(
        &'a self,
        endpoint: Endpoint,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                + Send
                + 'a,
        >,
    >;
}

impl<T> EndpointProfileRefreshRunner for Arc<T>
where
    T: EndpointProfileRefreshRunner + ?Sized,
{
    fn list_targets<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
        self.as_ref().list_targets()
    }

    fn refresh_endpoint<'a>(
        &'a self,
        endpoint: Endpoint,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                + Send
                + 'a,
        >,
    > {
        self.as_ref().refresh_endpoint(endpoint)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableEndpointProfileRefreshRunner;

impl EndpointProfileRefreshRunner for UnavailableEndpointProfileRefreshRunner {
    fn list_targets<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
        Box::pin(async { Vec::new() })
    }

    fn refresh_endpoint<'a>(
        &'a self,
        _endpoint: Endpoint,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(EndpointRefreshRunError::new(
                "endpoint refresh is not configured",
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRefreshRunError {
    pub message: String,
}

impl EndpointRefreshRunError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EndpointRefreshRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EndpointRefreshRunError {}

impl From<StoreError> for EndpointRefreshRunError {
    fn from(error: StoreError) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Clone)]
pub struct OneBotEndpointProfileRefreshRunner<C, F> {
    store: SqliteStore,
    registry: OneBotEndpointRegistry<C>,
    avatar_fetcher: F,
    avatar_options: AvatarRefreshOptions,
    avatar_limit: u64,
    custom_emoji: Option<EndpointRefreshCustomEmojiConfig>,
}

#[derive(Clone)]
struct EndpointRefreshCustomEmojiConfig {
    publisher: Arc<dyn CustomEmojiPublisher>,
    options: CustomEmojiRefreshOptions,
}

impl<C, F> OneBotEndpointProfileRefreshRunner<C, F> {
    pub fn new(store: SqliteStore, registry: OneBotEndpointRegistry<C>, avatar_fetcher: F) -> Self {
        Self {
            store,
            registry,
            avatar_fetcher,
            avatar_options: AvatarRefreshOptions::default(),
            avatar_limit: DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT,
            custom_emoji: None,
        }
    }

    pub fn with_avatar_options(mut self, avatar_options: AvatarRefreshOptions) -> Self {
        self.avatar_options = avatar_options;
        self
    }

    pub fn with_avatar_limit(mut self, avatar_limit: u64) -> Self {
        self.avatar_limit = avatar_limit;
        self
    }

    pub fn with_custom_emoji_publisher(
        mut self,
        publisher: Arc<dyn CustomEmojiPublisher>,
        options: CustomEmojiRefreshOptions,
    ) -> Self {
        self.custom_emoji = Some(EndpointRefreshCustomEmojiConfig { publisher, options });
        self
    }
}

impl<C, F> EndpointProfileRefreshRunner for OneBotEndpointProfileRefreshRunner<C, F>
where
    C: OneBotProfileClient + OneBotSendMsgClient + Clone + Send + Sync + 'static,
    F: AvatarFetcher + Clone + Send + Sync + 'static,
{
    fn list_targets<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Vec<EndpointRefreshTarget>> + Send + 'a>> {
        Box::pin(async move {
            let mut targets = Vec::new();
            for (endpoint, sender) in self.registry.list_senders().await {
                let display_name = sender
                    .client()
                    .get_login_info()
                    .await
                    .ok()
                    .map(|info| info.display_name());
                targets.push(EndpointRefreshTarget::new(endpoint, display_name));
            }
            targets
        })
    }

    fn refresh_endpoint<'a>(
        &'a self,
        endpoint: Endpoint,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<EndpointProfileRefreshReport, EndpointRefreshRunError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(sender) = self.registry.sender_for_endpoint(&endpoint).await else {
                return Err(EndpointRefreshRunError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            let client = sender.client().clone();
            let avatar_fetcher = self.avatar_fetcher.clone();
            let job = EndpointProfileRefreshJob::new(self.store.clone(), client, avatar_fetcher)
                .with_avatar_refresh_options(self.avatar_options)
                .with_avatar_limit(self.avatar_limit);

            match &self.custom_emoji {
                Some(custom_emoji) => {
                    let report = job
                        .with_custom_emoji_publisher(
                            custom_emoji.publisher.clone(),
                            custom_emoji.options.clone(),
                        )
                        .refresh_endpoint(&endpoint)
                        .await?;
                    Ok(report)
                }
                None => Ok(job.refresh_endpoint(&endpoint).await?),
            }
        })
    }
}

fn non_empty_owned(value: String) -> Option<String> {
    let value = value.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

#[derive(Clone)]
pub struct RemotePeerRefreshJob<F> {
    store: SqliteStore,
    avatar: AvatarRefreshService<F>,
    custom_emoji: Option<CustomEmojiRefreshService<Arc<dyn CustomEmojiPublisher>>>,
}

impl<F> RemotePeerRefreshJob<F> {
    pub fn new(store: SqliteStore, avatar_fetcher: F) -> Self {
        Self {
            store: store.clone(),
            avatar: AvatarRefreshService::new(store, avatar_fetcher),
            custom_emoji: None,
        }
    }

    pub fn with_avatar_refresh_options(mut self, options: AvatarRefreshOptions) -> Self {
        self.avatar = self.avatar.with_options(options);
        self
    }

    pub fn with_custom_emoji_publisher(
        mut self,
        publisher: Arc<dyn CustomEmojiPublisher>,
        options: CustomEmojiRefreshOptions,
    ) -> Self {
        self.custom_emoji = Some(CustomEmojiRefreshService::new(
            self.store.clone(),
            publisher,
            options,
        ));
        self
    }
}

impl<F> RemotePeerRefreshJob<F>
where
    F: AvatarFetcher,
{
    pub async fn refresh_peer(
        &self,
        key: &RemotePeerKey,
    ) -> Result<RemotePeerRefreshReport, StoreError> {
        let Some(peer) = self.store.remote_peer_by_key(key).await? else {
            return Ok(RemotePeerRefreshReport {
                missing_peer: true,
                ..RemotePeerRefreshReport::default()
            });
        };

        let avatar = self.avatar.refresh_stored_peer(peer).await?;
        let custom_emoji = match &self.custom_emoji {
            Some(service) => match self.store.remote_peer_by_key(key).await? {
                Some(peer) => Some(service.refresh_stored_peer(peer).await?),
                None => None,
            },
            None => None,
        };

        Ok(RemotePeerRefreshReport {
            missing_peer: false,
            avatar,
            custom_emoji,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemotePeerRefreshReport {
    pub missing_peer: bool,
    pub avatar: AvatarRefreshReport,
    pub custom_emoji: Option<CustomEmojiRefreshReport>,
}

impl RemotePeerRefreshReport {
    pub fn is_complete_success(&self) -> bool {
        self.avatar.is_complete_success()
            && self
                .custom_emoji
                .as_ref()
                .is_none_or(CustomEmojiRefreshReport::is_complete_success)
    }
}

#[derive(Clone)]
pub struct SpawnRemotePeerRefreshTrigger<F> {
    job: RemotePeerRefreshJob<F>,
    background: BackgroundTasks,
    /// Where this path's operator alerts go IN ADDITION to the log; `None` keeps them log-only.
    ///
    /// This is the LAZY badging path — a sender's first message — so it is where a slot pool first
    /// fills and where a lone replace can close a set. Wiring it is therefore not optional in
    /// production, even though the type allows `None` for tests.
    custom_emoji_alert_sink: Option<Arc<dyn CustomEmojiAlertSink>>,
}

impl<F> SpawnRemotePeerRefreshTrigger<F> {
    pub fn new(store: SqliteStore, avatar_fetcher: F) -> Self {
        Self {
            job: RemotePeerRefreshJob::new(store, avatar_fetcher),
            background: BackgroundTasks::new(),
            custom_emoji_alert_sink: None,
        }
    }

    /// Track the spawned refreshes in the runtime's supervision tree (§8): pass
    /// `RuntimeSupervisor::background_tasks()` so shutdown drains them. Defaults to a standalone
    /// handle (untracked by any supervisor) when not set.
    pub fn with_background_tasks(mut self, background: BackgroundTasks) -> Self {
        self.background = background;
        self
    }

    pub fn with_avatar_refresh_options(mut self, options: AvatarRefreshOptions) -> Self {
        self.job = self.job.with_avatar_refresh_options(options);
        self
    }

    /// Wire custom-emoji badging for this path, together with where its operator alerts go.
    ///
    /// The alert sink is a PARAMETER OF THIS CALL rather than its own builder method on purpose.
    /// This path is one of three refresh consumers that each hold their own clone of the sink, and
    /// giving a consumer the publisher while forgetting its sink is a failure with no symptom: the
    /// alert is logged, nothing is escalated, and the bridge looks healthy. Nor is it catchable by
    /// the obvious test — each consumer's own test proves only that consumer. Bundling the two here
    /// means the only way to lose alerts for this path is to also lose badging for it, which is not
    /// silent. Pass `None` to keep alerts log-only.
    pub fn with_custom_emoji_publisher(
        mut self,
        publisher: Arc<dyn CustomEmojiPublisher>,
        options: CustomEmojiRefreshOptions,
        alert_sink: Option<Arc<dyn CustomEmojiAlertSink>>,
    ) -> Self {
        self.job = self.job.with_custom_emoji_publisher(publisher, options);
        self.custom_emoji_alert_sink = alert_sink;
        self
    }
}

impl<F> RemotePeerRefreshTrigger for SpawnRemotePeerRefreshTrigger<F>
where
    F: AvatarFetcher + Clone + Send + Sync + 'static,
{
    fn trigger_remote_peer_refresh(&self, key: RemotePeerKey) {
        let job = self.job.clone();
        let alert_sink = self.custom_emoji_alert_sink.clone();
        self.background.spawn(async move {
            let report = job.refresh_peer(&key).await;
            match report {
                Ok(report) => {
                    if report.is_complete_success() {
                        log::info!(
                            "refreshed remote peer avatar state for {}:{}:{}: avatar_changed={}, custom_emoji_refreshed={}",
                            key.im_type.as_str(),
                            key.peer_type.as_str(),
                            key.remote_id,
                            report.avatar.changed,
                            report
                                .custom_emoji
                                .as_ref()
                                .map_or(0, |report| report.refreshed)
                        );
                    } else {
                        log::warn!(
                            "refreshed remote peer avatar state for {}:{}:{} with partial failures: avatar_failures={} [{}], custom_emoji_failures={} [{}]",
                            key.im_type.as_str(),
                            key.peer_type.as_str(),
                            key.remote_id,
                            report.avatar.failures.len(),
                            report.avatar.failure_detail(),
                            report
                                .custom_emoji
                                .as_ref()
                                .map_or(0, |report| report.failures.len()),
                            report
                                .custom_emoji
                                .as_ref()
                                .map(CustomEmojiRefreshReport::failure_detail)
                                .unwrap_or_default()
                        );
                    }
                    // Lazy badging happens HERE (a sender's first message), so the slot-pool-full
                    // ceiling is hit on this path — surface the distinct operator alerts.
                    if let Some(custom_emoji) = report.custom_emoji.as_ref() {
                        crate::services::custom_emoji::dispatch_operator_alerts(
                            &format!(
                                "{}:{}:{}",
                                key.im_type.as_str(),
                                key.peer_type.as_str(),
                                key.remote_id,
                            ),
                            custom_emoji,
                            alert_sink.as_deref(),
                        )
                        .await;
                    }
                }
                Err(error) => {
                    log::warn!(
                        "failed to refresh remote peer avatar state for {}:{}:{}: {}",
                        key.im_type.as_str(),
                        key.peer_type.as_str(),
                        key.remote_id,
                        error
                    );
                }
            }
        });
    }
}

#[derive(Debug, Clone)]
pub struct EndpointProfileRefreshJob<C, F, P = NoCustomEmojiPublisher> {
    store: SqliteStore,
    profile: OneBotProfileRefreshService<C>,
    avatar: AvatarRefreshService<F>,
    custom_emoji: Option<CustomEmojiRefreshService<P>>,
    avatar_limit: u64,
}

impl<C, F> EndpointProfileRefreshJob<C, F, NoCustomEmojiPublisher> {
    pub fn new(store: SqliteStore, profile_client: C, avatar_fetcher: F) -> Self {
        Self {
            store: store.clone(),
            profile: OneBotProfileRefreshService::new(store.clone(), profile_client),
            avatar: AvatarRefreshService::new(store, avatar_fetcher),
            custom_emoji: None,
            avatar_limit: DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT,
        }
    }
}

impl<C, F, P> EndpointProfileRefreshJob<C, F, P> {
    pub fn with_avatar_limit(mut self, avatar_limit: u64) -> Self {
        self.avatar_limit = avatar_limit;
        self
    }

    pub fn with_avatar_refresh_options(mut self, options: AvatarRefreshOptions) -> Self {
        self.avatar = self.avatar.with_options(options);
        self
    }
}

impl<C, F> EndpointProfileRefreshJob<C, F, NoCustomEmojiPublisher> {
    pub fn with_custom_emoji_publisher<P>(
        self,
        publisher: P,
        options: CustomEmojiRefreshOptions,
    ) -> EndpointProfileRefreshJob<C, F, P> {
        EndpointProfileRefreshJob {
            custom_emoji: Some(CustomEmojiRefreshService::new(
                self.store.clone(),
                publisher,
                options,
            )),
            store: self.store,
            profile: self.profile,
            avatar: self.avatar,
            avatar_limit: self.avatar_limit,
        }
    }
}

impl<C, F, P> EndpointProfileRefreshJob<C, F, P>
where
    C: OneBotProfileClient,
    F: AvatarFetcher,
    P: CustomEmojiPublisher,
{
    pub async fn refresh_endpoint(
        &self,
        endpoint: &Endpoint,
    ) -> Result<EndpointProfileRefreshReport, StoreError> {
        let profile = self.profile.refresh_endpoint(endpoint).await?;
        let avatar = self
            .avatar
            .refresh_im_type_candidates(endpoint.im_type, self.avatar_limit, 0)
            .await?;
        let custom_emoji = match &self.custom_emoji {
            Some(service) => Some(service.refresh_im_type_candidates(endpoint.im_type).await?),
            None => None,
        };

        Ok(EndpointProfileRefreshReport {
            profile,
            avatar,
            custom_emoji,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoCustomEmojiPublisher;

impl CustomEmojiPublisher for NoCustomEmojiPublisher {
    fn publish_custom_emoji<'a>(
        &'a self,
        _request: crate::services::CustomEmojiPublishRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        crate::services::CustomEmojiPublishReceipt,
                        crate::services::CustomEmojiPublishError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(crate::services::CustomEmojiPublishError::new(
                "custom emoji publisher is not configured",
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointProfileRefreshReport {
    pub profile: OneBotProfileRefreshReport,
    pub avatar: AvatarRefreshReport,
    pub custom_emoji: Option<CustomEmojiRefreshReport>,
}

impl EndpointProfileRefreshReport {
    pub fn is_complete_success(&self) -> bool {
        let custom_emoji_success = match &self.custom_emoji {
            Some(report) => report.is_complete_success(),
            None => true,
        };

        self.profile.is_complete_success()
            && self.avatar.is_complete_success()
            && custom_emoji_success
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{
        DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT, EndpointProfileRefreshJob,
        EndpointProfileRefreshRunner, OneBotEndpointProfileRefreshRunner, RemotePeerRefreshJob,
        SpawnRemotePeerRefreshTrigger,
    };
    use crate::adapters::onebot::protocol::{SendMsg, SendMsgResponse};
    use crate::adapters::onebot::{OneBotEndpointRegistry, OneBotSendError, OneBotSendMsgClient};
    use crate::background::BackgroundTasks;
    use crate::domain::{
        Endpoint, ImType, PeerType, RemoteChatKey, RemoteGroupMemberProfile, RemoteGroupProfile,
        RemotePeerKey, RemoteUserProfile,
    };
    use crate::services::RemotePeerRefreshTrigger;
    use crate::services::{
        AvatarFetchError, AvatarFetcher, AvatarRefreshOptions, CustomEmojiPublishError,
        CustomEmojiPublishReceipt, CustomEmojiPublishRequest, CustomEmojiPublisher,
        CustomEmojiRefreshOptions, OneBotProfileClient, OneBotProfileClientError,
        OneBotProfileRefreshFailure, avatar_bytes_hash,
    };
    use crate::store::SqliteStore;

    #[derive(Clone)]
    struct FakeProfileClient {
        login_info: Result<RemoteUserProfile, OneBotProfileClientError>,
        friends: Result<Vec<RemoteUserProfile>, OneBotProfileClientError>,
        groups: Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>,
        group_members:
            HashMap<String, Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeProfileClient {
        fn with_data(friends: Vec<RemoteUserProfile>, groups: Vec<RemoteGroupProfile>) -> Self {
            Self {
                login_info: Ok(friend("10001", "Bridge Account", None)),
                friends: Ok(friends),
                groups: Ok(groups),
                group_members: HashMap::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn friend_failure(groups: Vec<RemoteGroupProfile>) -> Self {
            Self {
                login_info: Ok(friend("10001", "Bridge Account", None)),
                friends: Err(OneBotProfileClientError::new("friend list failed")),
                groups: Ok(groups),
                group_members: HashMap::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_group_members(
            mut self,
            group_id: &str,
            response: Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>,
        ) -> Self {
            self.group_members.insert(group_id.to_owned(), response);
            self
        }

        fn with_login_info(
            mut self,
            login_info: Result<RemoteUserProfile, OneBotProfileClientError>,
        ) -> Self {
            self.login_info = login_info;
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl OneBotProfileClient for FakeProfileClient {
        fn get_login_info<'a>(
            &'a self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<RemoteUserProfile, OneBotProfileClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push("get_login_info".to_owned());
                self.login_info.clone()
            })
        }

        fn get_friend_list<'a>(
            &'a self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<RemoteUserProfile>, OneBotProfileClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push("get_friend_list".to_owned());
                self.friends.clone()
            })
        }

        fn get_group_list<'a>(
            &'a self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push("get_group_list".to_owned());
                self.groups.clone()
            })
        }

        fn get_group_member_list<'a>(
            &'a self,
            group_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("get_group_member_list:{group_id}"));
                self.group_members
                    .get(group_id)
                    .cloned()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }
    }

    impl OneBotSendMsgClient for FakeProfileClient {
        fn send_msg<'a>(
            &'a self,
            _action: SendMsg,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<SendMsgResponse, OneBotSendError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(OneBotSendError::definite(
                    "not used by profile refresh tests",
                ))
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeAvatarFetcher {
        responses: HashMap<String, Result<Vec<u8>, AvatarFetchError>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeAvatarFetcher {
        fn with_response(mut self, url: &str, response: Result<Vec<u8>, AvatarFetchError>) -> Self {
            self.responses.insert(url.to_owned(), response);
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl AvatarFetcher for FakeAvatarFetcher {
        fn fetch_avatar<'a>(
            &'a self,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>,
        > {
            Box::pin(async move {
                self.calls.lock().unwrap().push(url.to_owned());
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(AvatarFetchError::new("missing fake response")))
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeCustomEmojiPublisher {
        requests: Arc<Mutex<Vec<CustomEmojiPublishRequest>>>,
    }

    impl FakeCustomEmojiPublisher {
        fn requests(&self) -> Vec<CustomEmojiPublishRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl CustomEmojiPublisher for FakeCustomEmojiPublisher {
        fn publish_custom_emoji<'a>(
            &'a self,
            request: CustomEmojiPublishRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let slot_number = request.slot_number;
                self.requests.lock().unwrap().push(request);
                Ok(CustomEmojiPublishReceipt::new(format!(
                    "emoji-{slot_number}"
                )))
            })
        }
    }

    #[tokio::test]
    async fn endpoint_refresh_runs_profile_then_endpoint_avatar_refresh() {
        let store = migrated_store().await;
        let profile = FakeProfileClient::with_data(
            vec![friend("10002", "Alice", Some("Alice Remark"))],
            vec![group("42", "Alpha Group")],
        )
        .with_group_members(
            "42",
            Ok(vec![group_member("42", "10003", "Bob", Some("Bob Card"))]),
        );
        let avatar = FakeAvatarFetcher::default()
            .with_response(
                "https://example.com/10002.png",
                Ok(b"alice-avatar".to_vec()),
            )
            .with_response(
                "https://example.com/group-42.png",
                Ok(b"group-avatar".to_vec()),
            )
            .with_response(
                "https://example.com/member-10003.png",
                Ok(b"bob-avatar".to_vec()),
            );
        let job = EndpointProfileRefreshJob::new(store.clone(), profile.clone(), avatar.clone())
            .with_avatar_refresh_options(no_delay_avatar_options());

        let report = job.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(report.profile.friends_seen, 1);
        assert_eq!(report.profile.groups_seen, 1);
        assert_eq!(report.profile.group_members_seen, 1);
        assert_eq!(report.avatar.checked, 3);
        assert_eq!(report.avatar.changed, 3);
        assert!(report.is_complete_success());
        assert_eq!(
            profile.calls(),
            vec![
                "get_friend_list",
                "get_group_list",
                "get_group_member_list:42"
            ]
        );
        assert_eq!(
            avatar.calls(),
            vec![
                "https://example.com/10002.png",
                "https://example.com/group-42.png",
                "https://example.com/member-10003.png"
            ]
        );

        let alice = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10002"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            alice.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"alice-avatar").as_str())
        );

        let bob = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            bob.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"bob-avatar").as_str())
        );
    }

    #[tokio::test]
    async fn endpoint_refresh_runner_uses_registered_onebot_endpoint() {
        let store = migrated_store().await;
        let profile = FakeProfileClient::with_data(
            vec![friend("10002", "Alice", Some("Alice Remark"))],
            Vec::new(),
        );
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/10002.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let registry = OneBotEndpointRegistry::new();
        registry.register_client(endpoint(), profile.clone()).await;
        let runner =
            OneBotEndpointProfileRefreshRunner::new(store.clone(), registry, avatar.clone())
                .with_avatar_options(no_delay_avatar_options());

        let report = runner.refresh_endpoint(endpoint()).await.unwrap();

        assert_eq!(report.profile.friends_seen, 1);
        assert_eq!(report.avatar.changed, 1);
        assert_eq!(profile.calls(), vec!["get_friend_list", "get_group_list"]);
        assert_eq!(avatar.calls(), vec!["https://example.com/10002.png"]);
    }

    #[tokio::test]
    async fn endpoint_refresh_runner_reports_disconnected_endpoint() {
        let runner = OneBotEndpointProfileRefreshRunner::new(
            migrated_store().await,
            OneBotEndpointRegistry::<FakeProfileClient>::new(),
            FakeAvatarFetcher::default(),
        );

        let error = runner.refresh_endpoint(endpoint()).await.unwrap_err();

        assert_eq!(error.message, "OneBot endpoint qq:10001 is not connected");
    }

    #[tokio::test]
    async fn endpoint_refresh_runner_lists_connected_targets_with_login_info() {
        let first = FakeProfileClient::with_data(Vec::new(), Vec::new())
            .with_login_info(Ok(friend("10001", "Main QQ", None)));
        let second = FakeProfileClient::with_data(Vec::new(), Vec::new())
            .with_login_info(Err(OneBotProfileClientError::new("login lookup failed")));
        let registry = OneBotEndpointRegistry::new();
        registry
            .register_client(Endpoint::new(ImType::Qq, "10001"), first)
            .await;
        registry
            .register_client(Endpoint::new(ImType::WeChat, "wxid_self"), second)
            .await;
        let runner = OneBotEndpointProfileRefreshRunner::new(
            migrated_store().await,
            registry,
            FakeAvatarFetcher::default(),
        );

        let targets = runner.list_targets().await;

        assert_eq!(
            targets,
            vec![
                super::EndpointRefreshTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    Some("Main QQ".to_owned()),
                ),
                super::EndpointRefreshTarget::endpoint_only(Endpoint::new(
                    ImType::WeChat,
                    "wxid_self",
                )),
            ]
        );
    }

    #[tokio::test]
    async fn endpoint_refresh_keeps_profile_failures_in_report_and_still_refreshes_avatars() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha Group"),
                Some("https://example.com/group-42.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint(), PeerType::Group, "42"),
                Some("Alpha Group"),
            )
            .await
            .unwrap();
        let profile = FakeProfileClient::friend_failure(vec![]);
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/group-42.png",
            Ok(b"group-avatar".to_vec()),
        );
        let job = EndpointProfileRefreshJob::new(store, profile, avatar)
            .with_avatar_refresh_options(no_delay_avatar_options());

        let report = job.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(
            report.profile.failures,
            vec![OneBotProfileRefreshFailure {
                action: "get_friend_list",
                message: "friend list failed".to_owned(),
            }]
        );
        assert_eq!(report.avatar.checked, 1);
        assert_eq!(report.avatar.changed, 1);
        assert!(!report.is_complete_success());
    }

    #[tokio::test]
    async fn endpoint_refresh_only_scans_avatar_candidates_for_target_im_type() {
        let store = migrated_store().await;
        let first_endpoint = endpoint();
        let second_endpoint = Endpoint::new(ImType::WeChat, "wxid_self");
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10002"),
                Some("Alice"),
                Some("https://example.com/alice.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(first_endpoint.clone(), PeerType::User, "10002"),
                Some("Alice"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::WeChat, PeerType::User, "wxid_bob"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(second_endpoint, PeerType::User, "wxid_bob"),
                Some("Bob"),
            )
            .await
            .unwrap();
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/alice.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let job = EndpointProfileRefreshJob::new(
            store,
            FakeProfileClient::with_data(vec![], vec![]),
            avatar.clone(),
        )
        .with_avatar_refresh_options(no_delay_avatar_options());

        let report = job.refresh_endpoint(&first_endpoint).await.unwrap();

        assert_eq!(report.avatar.checked, 1);
        assert_eq!(avatar.calls(), vec!["https://example.com/alice.png"]);
    }

    #[tokio::test]
    async fn endpoint_bulk_refresh_does_not_badge_a_newly_seen_unbadged_peer() {
        // The bulk endpoint refresh refreshes EXISTING badges only; a newly-seen peer (here created
        // by the profile refresh) is NOT bulk-badged — it gets badged lazily by the message-triggered
        // per-peer path when it actually sends. This is what stops the whole address book from being
        // badged (and the resulting sticker-set-creation storm).
        let store = migrated_store().await;
        let profile = FakeProfileClient::with_data(
            vec![friend("10002", "Alice", Some("Alice Remark"))],
            vec![],
        );
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/10002.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let emoji_publisher = FakeCustomEmojiPublisher::default();
        let job = EndpointProfileRefreshJob::new(store.clone(), profile, avatar)
            .with_avatar_refresh_options(no_delay_avatar_options())
            .with_custom_emoji_publisher(
                emoji_publisher.clone(),
                CustomEmojiRefreshOptions::new("teleporter_bot", 400).unwrap(),
            );

        let report = job.refresh_endpoint(&endpoint()).await.unwrap();

        let custom_emoji = report.custom_emoji.unwrap();
        assert_eq!(
            custom_emoji.checked, 0,
            "an unbadged peer must not be bulk-badged",
        );
        assert!(custom_emoji.is_complete_success());
        assert!(emoji_publisher.requests().is_empty());
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&RemotePeerKey::new(
                    ImType::Qq,
                    PeerType::User,
                    "10002",
                ))
                .await
                .unwrap()
                .is_none(),
            "bulk refresh must not allocate a slot for an unbadged peer",
        );
    }

    #[tokio::test]
    async fn remote_peer_refresh_updates_one_avatar_and_custom_emoji() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10002");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                None,
            )
            .await
            .unwrap();
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/alice.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let emoji_publisher = FakeCustomEmojiPublisher::default();
        let emoji_publisher_arc: Arc<dyn CustomEmojiPublisher> = Arc::new(emoji_publisher.clone());
        let job = RemotePeerRefreshJob::new(store.clone(), avatar.clone())
            .with_avatar_refresh_options(no_delay_avatar_options())
            .with_custom_emoji_publisher(
                emoji_publisher_arc,
                CustomEmojiRefreshOptions::new("teleporter_bot", 400).unwrap(),
            );

        let report = job.refresh_peer(&peer_key).await.unwrap();

        assert_eq!(report.avatar.checked, 1);
        assert_eq!(report.avatar.changed, 1);
        assert!(report.is_complete_success());
        let custom_emoji = report.custom_emoji.as_ref().unwrap();
        assert_eq!(custom_emoji.checked, 1);
        assert_eq!(custom_emoji.refreshed, 1);
        assert_eq!(avatar.calls(), vec!["https://example.com/alice.png"]);
        let peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();
        assert_eq!(
            peer.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"alice-avatar").as_str())
        );
        let requests = emoji_publisher.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].avatar_hash,
            avatar_bytes_hash(b"alice-avatar").as_str()
        );
    }

    // Group peers reach this shared per-peer refresh path (chat-profile completion triggers it
    // with a Group key). A group badge renders only in the management-chat group header; this
    // group has no chat rows at all (no surface), so it must refresh its avatar WITHOUT claiming
    // a slot from the dense custom-emoji pool.
    #[tokio::test]
    async fn remote_peer_refresh_skips_custom_emoji_for_group_peer_without_surface() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "42");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Some Group"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/group.png",
            Ok(b"group-avatar".to_vec()),
        );
        let emoji_publisher = FakeCustomEmojiPublisher::default();
        let emoji_publisher_arc: Arc<dyn CustomEmojiPublisher> = Arc::new(emoji_publisher.clone());
        let job = RemotePeerRefreshJob::new(store.clone(), avatar.clone())
            .with_avatar_refresh_options(no_delay_avatar_options())
            .with_custom_emoji_publisher(
                emoji_publisher_arc,
                CustomEmojiRefreshOptions::new("teleporter_bot", 400).unwrap(),
            );

        let report = job.refresh_peer(&peer_key).await.unwrap();

        assert_eq!(report.avatar.checked, 1);
        assert_eq!(report.avatar.changed, 1);
        let custom_emoji = report.custom_emoji.as_ref().unwrap();
        assert_eq!(custom_emoji.refreshed, 0);
        assert_eq!(custom_emoji.skipped_no_badge_surface, 1);
        assert!(
            emoji_publisher.requests().is_empty(),
            "a group peer must not reach the custom-emoji publisher",
        );
        assert!(
            store
                .custom_emoji_slot_by_remote_peer(&peer_key)
                .await
                .unwrap()
                .is_none(),
            "a group peer must not claim a custom-emoji slot",
        );
    }

    #[tokio::test]
    async fn spawn_trigger_runs_refresh_inside_injected_background_tasks() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10002");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                None,
            )
            .await
            .unwrap();
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/alice.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let background = BackgroundTasks::new();
        let trigger = SpawnRemotePeerRefreshTrigger::new(store.clone(), avatar)
            .with_avatar_refresh_options(no_delay_avatar_options())
            .with_background_tasks(background.clone());

        // Fire-and-forget: the trigger returns immediately, the refresh runs on a tracked task.
        trigger.trigger_remote_peer_refresh(peer_key.clone());

        // Drain (no cancel) must await the tracked refresh to completion — proving it ran inside the
        // injected handle's tracker and that shutdown would drain it (§8).
        background.drain().await;

        let peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();
        assert_eq!(
            peer.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"alice-avatar").as_str()),
            "the refresh spawned on the injected BackgroundTasks must have updated the peer avatar",
        );
    }

    /// The LAZY path escalates a set closure to the injected sink.
    ///
    /// Wiring the sink into `dispatch_operator_alerts` is only half the job; each of the three
    /// consumers has to actually hold one. This is the consumer that matters most — a sender's first
    /// message is where a pool fills and where a lone replace can close a set — and an unwired one
    /// fails silently, logging the alert and going no further.
    #[tokio::test]
    async fn the_lazy_trigger_escalates_a_set_closure_to_its_alert_sink() {
        #[derive(Clone, Default)]
        struct DriftRefusingPublisher;

        impl CustomEmojiPublisher for DriftRefusingPublisher {
            fn publish_custom_emoji<'a>(
                &'a self,
                _request: CustomEmojiPublishRequest,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<CustomEmojiPublishReceipt, CustomEmojiPublishError>,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async {
                    Err(CustomEmojiPublishError::layout_drift(
                        "remote layout contradicts the database",
                    ))
                })
            }
        }

        #[derive(Default)]
        struct RecordingAlertSink {
            delivered: Arc<Mutex<Vec<String>>>,
        }

        impl crate::services::CustomEmojiAlertSink for RecordingAlertSink {
            fn deliver<'a>(
                &'a self,
                _scope: &'a str,
                alert: &'a crate::services::OperatorAlert,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<(), crate::services::CustomEmojiAlertError>,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    self.delivered.lock().unwrap().push(alert.text.clone());
                    Ok(())
                })
            }
        }

        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10002");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                None,
            )
            .await
            .unwrap();
        let avatar = FakeAvatarFetcher::default().with_response(
            "https://example.com/alice.png",
            Ok(b"alice-avatar".to_vec()),
        );
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn crate::services::CustomEmojiAlertSink> = Arc::new(RecordingAlertSink {
            delivered: Arc::clone(&delivered),
        });
        let background = BackgroundTasks::new();
        let trigger = SpawnRemotePeerRefreshTrigger::new(store.clone(), avatar)
            .with_avatar_refresh_options(no_delay_avatar_options())
            .with_custom_emoji_publisher(
                Arc::new(DriftRefusingPublisher) as Arc<dyn CustomEmojiPublisher>,
                CustomEmojiRefreshOptions::new("teleporter_bot", 400).unwrap(),
                Some(sink),
            )
            .with_background_tasks(background.clone());

        trigger.trigger_remote_peer_refresh(peer_key.clone());
        background.drain().await;

        let delivered = delivered.lock().unwrap().clone();
        assert_eq!(
            delivered.len(),
            1,
            "the closure must reach the sink, not stop at the log: {delivered:?}",
        );
        assert!(delivered[0].contains("SEALED"), "{delivered:?}");
    }

    #[test]
    fn default_avatar_refresh_limit_is_bounded() {
        assert_eq!(DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT, 500);
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn no_delay_avatar_options() -> AvatarRefreshOptions {
        AvatarRefreshOptions::new(4, Duration::ZERO).unwrap()
    }

    fn friend(user_id: &str, nickname: &str, remark: Option<&str>) -> RemoteUserProfile {
        RemoteUserProfile {
            user_id: user_id.to_owned(),
            nickname: nickname.to_owned(),
            remark: remark.map(str::to_owned),
            avatar: Some(format!("https://example.com/{user_id}.png")),
        }
    }

    fn group(group_id: &str, group_name: &str) -> RemoteGroupProfile {
        RemoteGroupProfile {
            group_id: group_id.to_owned(),
            group_name: group_name.to_owned(),
            avatar: Some(format!("https://example.com/group-{group_id}.png")),
        }
    }

    fn group_member(
        group_id: &str,
        user_id: &str,
        nickname: &str,
        card: Option<&str>,
    ) -> RemoteGroupMemberProfile {
        RemoteGroupMemberProfile {
            group_id: group_id.to_owned(),
            user_id: user_id.to_owned(),
            nickname: nickname.to_owned(),
            card: card.map(str::to_owned),
            avatar: Some(format!("https://example.com/member-{user_id}.png")),
        }
    }
}
