use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::adapters::onebot::protocol::{
    GetFriendList, GetGroupInfo, GetGroupList, GetGroupMemberInfo, GetGroupMemberList,
    GetLoginInfo, GetStrangerInfo,
};
use crate::adapters::onebot::{OneBotEndpointClient, OneBotEndpointRegistry, OneBotSendMsgClient};
use crate::domain::{
    Endpoint, PeerType, PipelineDiagnosticKind, RemoteChatKey, RemoteGroupMemberProfile,
    RemoteGroupProfile, RemotePeerKey, RemoteUserProfile, ResolvedMessage, SenderIdentity,
    SourceChat,
};
use crate::store::{RemotePeerProfileUpsert, SqliteStore, StoreError};

use super::ResolvedMessageEnricher;
use super::avatar::constructed_avatar_url;

pub trait RemotePeerRefreshTrigger: Send + Sync {
    fn trigger_remote_peer_refresh(&self, key: RemotePeerKey);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopRemotePeerRefreshTrigger;

impl RemotePeerRefreshTrigger for NoopRemotePeerRefreshTrigger {
    fn trigger_remote_peer_refresh(&self, _key: RemotePeerKey) {}
}

#[derive(Debug, Clone)]
pub struct OneBotProfileRefreshService<C> {
    store: SqliteStore,
    client: C,
}

impl<C> OneBotProfileRefreshService<C> {
    pub fn new(store: SqliteStore, client: C) -> Self {
        Self { store, client }
    }
}

impl<C> OneBotProfileRefreshService<C>
where
    C: OneBotProfileClient,
{
    pub async fn refresh_endpoint(
        &self,
        endpoint: &Endpoint,
    ) -> Result<OneBotProfileRefreshReport, StoreError> {
        let mut report = OneBotProfileRefreshReport::default();

        // An oversized endpoint id (from a fabricated/rotating X-Self-ID) dooms EVERY remote_chat
        // write for this endpoint, so it is an endpoint-level failure, not a per-row skip. Check
        // once up front and bail: this both avoids the misclassification (a valid friend would
        // otherwise upsert its remote_peer, then fail on the chat, and look like a bad friend) and
        // keeps a hostile endpoint from doing any partial persistence.
        if !endpoint.login_id_within_persistable_size() {
            report.failures.push(OneBotProfileRefreshFailure {
                action: "endpoint",
                message: format!(
                    "endpoint login id is {} bytes (over the persistence cap); refresh skipped",
                    endpoint.login_user_id.len()
                ),
            });
            return Ok(report);
        }

        match self.client.get_friend_list().await {
            Ok(friends) => {
                for friend in friends {
                    let friend_id = friend.user_id.clone();
                    // With the endpoint proven in-cap above, an OversizedKey here is unambiguously
                    // the friend's OWN id. Skip that one entry (like the member-batch path) rather
                    // than aborting the refresh, so later friends/groups/avatars still run.
                    match self.store_friend(endpoint, friend).await {
                        Ok(()) => report.friends_seen += 1,
                        Err(StoreError::OversizedKey) => {
                            report.failures.push(OneBotProfileRefreshFailure {
                                action: "store_friend",
                                message: format!(
                                    "friend {}: oversized platform id skipped",
                                    bounded_id_for_report(&friend_id)
                                ),
                            })
                        }
                        Err(other) => return Err(other),
                    }
                }
            }
            Err(error) => report.failures.push(OneBotProfileRefreshFailure {
                action: "get_friend_list",
                message: error.message,
            }),
        }

        match self.client.get_group_list().await {
            Ok(groups) => {
                for group in groups {
                    let group_id = group.group_id.clone();
                    match self.store_group(endpoint, group).await {
                        Ok(()) => {
                            report.groups_seen += 1;
                            self.refresh_group_members(endpoint, &group_id, &mut report)
                                .await?;
                        }
                        // Endpoint proven in-cap: this is the group's OWN id. Skip it and its
                        // member refresh, keep the rest.
                        Err(StoreError::OversizedKey) => {
                            report.failures.push(OneBotProfileRefreshFailure {
                                action: "store_group",
                                message: format!(
                                    "group {}: oversized platform id skipped",
                                    bounded_id_for_report(&group_id)
                                ),
                            })
                        }
                        Err(other) => return Err(other),
                    }
                }
            }
            Err(error) => report.failures.push(OneBotProfileRefreshFailure {
                action: "get_group_list",
                message: error.message,
            }),
        }

        Ok(report)
    }

    async fn refresh_group_members(
        &self,
        endpoint: &Endpoint,
        group_id: &str,
        report: &mut OneBotProfileRefreshReport,
    ) -> Result<(), StoreError> {
        match self.client.get_group_member_list(group_id).await {
            Ok(members) => {
                // Collect the whole (already-fetched, in-memory) member page into one batch and write
                // it in a SINGLE transaction. The network round-trip is DONE above; everything below
                // is pure DB, so the write lock is held briefly per group rather than thousands of
                // separate autocommits (one per member) hammering the single writer at startup.
                let batch: Vec<RemotePeerProfileUpsert> = members
                    .into_iter()
                    .map(|member| group_member_peer_upsert(endpoint, member))
                    .collect();
                report.group_members_seen += batch.len();
                self.store.upsert_remote_peers_batch(&batch).await?;
            }
            Err(error) => report.failures.push(OneBotProfileRefreshFailure {
                action: "get_group_member_list",
                message: format!("group {group_id}: {}", error.message),
            }),
        }

        Ok(())
    }

    async fn store_friend(
        &self,
        endpoint: &Endpoint,
        friend: RemoteUserProfile,
    ) -> Result<(), StoreError> {
        store_friend_profile(&self.store, endpoint, friend).await
    }

    async fn store_group(
        &self,
        endpoint: &Endpoint,
        group: RemoteGroupProfile,
    ) -> Result<(), StoreError> {
        store_group_profile(&self.store, endpoint, group).await
    }
}

/// Default for the per-group message-triggered profile lookup throttle: a group's profile (name +
/// avatar) is re-fetched from OneBot at most once per this interval per group, so a group that is
/// genuinely unnamed (OneBot returns an empty `group_name`) does not fire a `get_group_info` call on
/// every single message. Overridable via `chat_lookup_throttle_minutes`. The periodic full refresh
/// and the per-connect refresh re-fetch on their own cadence regardless.
pub const DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
pub struct OneBotProfileLookupEnricher<C, T = NoopRemotePeerRefreshTrigger> {
    store: SqliteStore,
    client: C,
    refresh_trigger: T,
    /// Minimum interval between message-triggered profile lookups for the same group. Defaults to
    /// [`DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE`]; `Duration::ZERO` disables the throttle.
    chat_lookup_throttle: Duration,
    /// Per-peer (group or sender) timestamp of the last message-triggered profile lookup, used to
    /// enforce [`Self::chat_lookup_throttle`]. Shared across clones so the limit holds process-wide;
    /// bounded by the number of distinct peers seen. In-memory only (resets on restart, where the
    /// per-connect refresh re-fetches anyway). Groups and senders share the map but never collide —
    /// a [`RemotePeerKey`] carries the peer type.
    chat_lookup_attempts: Arc<Mutex<HashMap<RemotePeerKey, Instant>>>,
    /// Whether custom-emoji badging is wired (a publisher is configured). Only then does a sender
    /// with an already-complete profile trigger a (lazy) per-peer refresh to create its badge —
    /// gated additionally by slot existence. When `false` the badging trigger is skipped entirely,
    /// so a non-custom-emoji deployment never pays the per-message refresh (notably the QQ avatar
    /// re-download, whose URL is identity-addressed). Defaults to `false`.
    custom_emoji_badging: bool,
}

impl<C> OneBotProfileLookupEnricher<C> {
    pub fn new(store: SqliteStore, client: C) -> Self {
        Self {
            store,
            client,
            refresh_trigger: NoopRemotePeerRefreshTrigger,
            chat_lookup_throttle: DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE,
            chat_lookup_attempts: Arc::new(Mutex::new(HashMap::new())),
            custom_emoji_badging: false,
        }
    }
}

impl<C, T> OneBotProfileLookupEnricher<C, T> {
    pub fn with_refresh_trigger<U>(self, refresh_trigger: U) -> OneBotProfileLookupEnricher<C, U> {
        OneBotProfileLookupEnricher {
            store: self.store,
            client: self.client,
            refresh_trigger,
            chat_lookup_throttle: self.chat_lookup_throttle,
            chat_lookup_attempts: self.chat_lookup_attempts,
            custom_emoji_badging: self.custom_emoji_badging,
        }
    }

    /// Overrides the per-group message-triggered lookup throttle (default
    /// [`DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE`]). `Duration::ZERO` disables it (every message may
    /// re-fetch a missing name/avatar).
    pub fn with_chat_lookup_throttle(mut self, throttle: Duration) -> Self {
        self.chat_lookup_throttle = throttle;
        self
    }

    /// Enable message-triggered lazy custom-emoji badging: a sender with an already-complete profile
    /// triggers a per-peer refresh (which creates its badge) on its next message, but ONLY when it
    /// has no badge slot yet. Wire this `true` exactly when a custom-emoji publisher is configured.
    pub fn with_custom_emoji_badging(mut self, enabled: bool) -> Self {
        self.custom_emoji_badging = enabled;
        self
    }
}

impl<C, T> ResolvedMessageEnricher for OneBotProfileLookupEnricher<C, T>
where
    C: OneBotProfileLookupClient,
    T: RemotePeerRefreshTrigger,
{
    fn enrich_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
        Box::pin(async move { self.enrich_resolved(resolved).await })
    }
}

impl<C, T> OneBotProfileLookupEnricher<C, T>
where
    C: OneBotProfileLookupClient,
    T: RemotePeerRefreshTrigger,
{
    pub async fn enrich_resolved(&self, mut resolved: ResolvedMessage) -> ResolvedMessage {
        let chat_key = match &resolved.message.chat {
            SourceChat::Remote(chat_key) => chat_key.clone(),
            SourceChat::Telegram(_) => return resolved,
        };

        self.refresh_chat_profile_if_missing(&chat_key, &mut resolved)
            .await;
        self.refresh_sender_profile_if_missing(&chat_key, &mut resolved)
            .await;
        resolved
    }

    async fn refresh_chat_profile_if_missing(
        &self,
        chat_key: &RemoteChatKey,
        resolved: &mut ResolvedMessage,
    ) {
        if chat_key.peer_type != PeerType::Group {
            return;
        }

        let peer_key = chat_key.peer_key();
        // Rate-limit the message-triggered lookup before touching the store, so a genuinely
        // unnamed group (OneBot returns an empty group_name) cannot fire a get_group_info call on
        // every message it sends.
        if !self.lookup_window_elapsed(&peer_key) {
            return;
        }
        let needs_lookup = match self.chat_profile_incomplete(&peer_key).await {
            Ok(needs_lookup) => needs_lookup,
            Err(error) => {
                record_profile_lookup_store_error(resolved, "inspect remote chat profile", error);
                return;
            }
        };
        if !needs_lookup {
            // Profile is complete, but a management-routed group may still lack its custom-emoji
            // badge (the `👥 [🙂 group] sender:` header) — e.g. badging was enabled after the
            // profile was cached, or the group only later lost its direct link. Mirror the sender
            // lazy-badge below: trigger a per-peer refresh ONLY when badging is wired, the group
            // has no slot yet, and a management-routed chat (the badge's one render surface)
            // actually exists — the same surface check gates allocation in the refresh service,
            // so this can never allocate for a linked/archived group. Runs at most once per
            // throttle window (`lookup_window_elapsed` above).
            if self.custom_emoji_badging {
                match self.store.custom_emoji_slot_by_remote_peer(&peer_key).await {
                    Ok(Some(_)) => {}
                    Ok(None) => match self
                        .store
                        .remote_peer_has_management_routed_chat(&peer_key)
                        .await
                    {
                        Ok(true) => self.refresh_trigger.trigger_remote_peer_refresh(peer_key),
                        Ok(false) => {}
                        Err(error) => record_profile_lookup_store_error(
                            resolved,
                            "inspect group badge surface",
                            error,
                        ),
                    },
                    Err(error) => record_profile_lookup_store_error(
                        resolved,
                        "inspect custom emoji slot",
                        error,
                    ),
                }
            }
            return;
        }

        match self
            .client
            .get_group_profile(&chat_key.endpoint, &chat_key.remote_id)
            .await
        {
            Ok(group) => {
                if let Err(error) = self.store_group_profile(&chat_key.endpoint, group).await {
                    record_profile_lookup_store_error(
                        resolved,
                        "store remote group profile",
                        error,
                    );
                } else {
                    self.refresh_trigger.trigger_remote_peer_refresh(peer_key);
                }
            }
            Err(error) => resolved.context.record_diagnostic(
                PipelineDiagnosticKind::EnrichmentFailed,
                format!(
                    "failed to lookup OneBot group profile {}:{}: {}",
                    chat_key.endpoint, chat_key.remote_id, error.message
                ),
            ),
        }
    }

    async fn refresh_sender_profile_if_missing(
        &self,
        chat_key: &RemoteChatKey,
        resolved: &mut ResolvedMessage,
    ) {
        let SenderIdentity::Remote(sender_key) = &resolved.message.sender.identity else {
            return;
        };
        if sender_key.peer_type != PeerType::User {
            return;
        }
        let sender_key = sender_key.clone();

        // Rate-limit the message-triggered sender lookup the same way as chats. Otherwise a sender
        // whose avatar can never be resolved — e.g. a WeChat user the OneBot returns no avatar for,
        // where `constructed_avatar_url` yields None so `avatar_url` stays permanently empty — would
        // re-fire a get_user_profile / get_group_member_profile RPC on EVERY message it sends. With
        // the throttle it is re-checked at most once per `chat_lookup_throttle`.
        if !self.lookup_window_elapsed(&sender_key) {
            return;
        }

        let needs_lookup = match self
            .ensure_sender_snapshot_and_needs_lookup(
                &sender_key,
                &resolved.message.sender.display_name,
            )
            .await
        {
            Ok(needs_lookup) => needs_lookup,
            Err(error) => {
                record_profile_lookup_store_error(resolved, "inspect remote sender profile", error);
                return;
            }
        };
        if !needs_lookup {
            // Profile is complete (avatar_url cached), but the sender may still lack a custom-emoji
            // badge — e.g. custom emoji was enabled after its profile was already cached, or the
            // badge's set was purged. Lazily create it by triggering a per-peer refresh, but ONLY
            // when (a) badging is wired and (b) the sender has no slot yet. Without the slot gate a
            // QQ sender (whose avatar URL is identity-addressed, so every refresh re-downloads the
            // avatar) would re-download once per throttle window forever; with it, the download
            // happens once at badge creation, then this is a single indexed slot read per window.
            // Avatar-change updates for already-badged senders are the periodic refresh's job.
            if self.custom_emoji_badging {
                match self
                    .store
                    .custom_emoji_slot_by_remote_peer(&sender_key)
                    .await
                {
                    Ok(None) => self.refresh_trigger.trigger_remote_peer_refresh(sender_key),
                    Ok(Some(_)) => {}
                    Err(error) => record_profile_lookup_store_error(
                        resolved,
                        "inspect custom emoji slot",
                        error,
                    ),
                }
            }
            return;
        }

        let result = if chat_key.peer_type == PeerType::Group {
            self.client
                .get_group_member_profile(
                    &chat_key.endpoint,
                    &chat_key.remote_id,
                    &sender_key.remote_id,
                )
                .await
                .map(LookedUpUserProfile::GroupMember)
        } else {
            self.client
                .get_user_profile(&chat_key.endpoint, &sender_key.remote_id)
                .await
                .map(LookedUpUserProfile::User)
        };

        match result {
            Ok(profile) => {
                if let Err(error) = self.store_user_profile(&chat_key.endpoint, profile).await {
                    record_profile_lookup_store_error(
                        resolved,
                        "store remote sender profile",
                        error,
                    );
                } else {
                    self.refresh_trigger.trigger_remote_peer_refresh(sender_key);
                }
            }
            Err(error) => resolved.context.record_diagnostic(
                PipelineDiagnosticKind::EnrichmentFailed,
                format!(
                    "failed to lookup OneBot sender profile {}:{}: {}",
                    chat_key.endpoint, sender_key.remote_id, error.message
                ),
            ),
        }
    }

    async fn ensure_sender_snapshot_and_needs_lookup(
        &self,
        sender_key: &RemotePeerKey,
        _sender_name: &str,
    ) -> Result<bool, StoreError> {
        let Some(peer) = self.store.remote_peer_by_key(sender_key).await? else {
            self.store
                .upsert_remote_peer(sender_key, None, None, None)
                .await?;
            return Ok(true);
        };

        Ok(peer
            .avatar_url
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty))
    }

    /// Whether the cached group profile is incomplete — missing its **name OR its avatar** — and so
    /// warrants a `get_group_profile` lookup. Previously this keyed only on the avatar, so a group
    /// that had an avatar but no name (e.g. the avatar arrived but `group_name` came back empty)
    /// would never have its name fetched again, even after it was later named upstream.
    async fn chat_profile_incomplete(&self, key: &RemotePeerKey) -> Result<bool, StoreError> {
        let Some(peer) = self.store.remote_peer_by_key(key).await? else {
            return Ok(true);
        };
        let name_missing = peer
            .profile_name
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
        let avatar_missing = peer
            .avatar_url
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
        Ok(name_missing || avatar_missing)
    }

    /// Returns `true` (and records the attempt) when this peer (group or sender) has not been looked
    /// up within [`Self::chat_lookup_throttle`]; otherwise `false`. Recording on every elapsed check
    /// (not only when a fetch follows) keeps a fully-resolved peer from re-querying the store on
    /// every message — it is re-checked at most once per interval.
    fn lookup_window_elapsed(&self, key: &RemotePeerKey) -> bool {
        let now = Instant::now();
        let mut attempts = self
            .chat_lookup_attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(last) = attempts.get(key)
            && now.duration_since(*last) < self.chat_lookup_throttle
        {
            return false;
        }
        attempts.insert(key.clone(), now);
        true
    }

    async fn store_group_profile(
        &self,
        endpoint: &Endpoint,
        group: RemoteGroupProfile,
    ) -> Result<(), StoreError> {
        store_group_profile(&self.store, endpoint, group).await
    }

    async fn store_user_profile(
        &self,
        endpoint: &Endpoint,
        profile: LookedUpUserProfile,
    ) -> Result<(), StoreError> {
        match profile {
            LookedUpUserProfile::User(user) => {
                store_friend_profile(&self.store, endpoint, user).await
            }
            LookedUpUserProfile::GroupMember(member) => {
                store_group_member_profile(&self.store, endpoint, member).await
            }
        }
    }
}

enum LookedUpUserProfile {
    User(RemoteUserProfile),
    GroupMember(RemoteGroupMemberProfile),
}

/// Render an attacker-controlled id for a failure report WITHOUT copying its full length. The ids
/// that reach the oversized-skip path can approach the WS message limit, and a failure report
/// stays live across the later roster/avatar/custom-emoji passes — so keep only a short prefix
/// plus the byte length instead of amplifying memory one full payload per skipped row.
fn bounded_id_for_report(id: &str) -> String {
    const PREFIX_BYTES: usize = 24;
    if id.len() <= PREFIX_BYTES {
        return id.to_owned();
    }
    // Cut on a char boundary at or before the prefix bound.
    let cut = (0..=PREFIX_BYTES)
        .rev()
        .find(|&i| id.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}…({} bytes)", &id[..cut], id.len())
}

async fn store_friend_profile(
    store: &SqliteStore,
    endpoint: &Endpoint,
    friend: RemoteUserProfile,
) -> Result<(), StoreError> {
    let user_id = friend.user_id.clone();
    let display_name = friend.display_name();
    let peer = RemotePeerKey::new(endpoint.im_type, PeerType::User, friend.user_id.clone());
    let avatar_url = friend
        .avatar
        .as_deref()
        .and_then(non_empty)
        .map(str::to_owned)
        .or_else(|| constructed_avatar_url(endpoint.im_type, PeerType::User, &user_id));
    store
        .upsert_remote_peer(
            &peer,
            non_empty(friend.nickname.as_str()),
            avatar_url.as_deref(),
            None,
        )
        .await?;
    store
        .upsert_remote_chat(
            &RemoteChatKey::new(endpoint.clone(), PeerType::User, user_id),
            non_empty(display_name.as_str()),
        )
        .await?;
    Ok(())
}

async fn store_group_profile(
    store: &SqliteStore,
    endpoint: &Endpoint,
    group: RemoteGroupProfile,
) -> Result<(), StoreError> {
    let peer = RemotePeerKey::new(endpoint.im_type, PeerType::Group, group.group_id.clone());
    let avatar_url = group
        .avatar
        .as_deref()
        .and_then(non_empty)
        .map(str::to_owned)
        .or_else(|| constructed_avatar_url(endpoint.im_type, PeerType::Group, &group.group_id));
    store
        .upsert_remote_peer(
            &peer,
            non_empty(group.group_name.as_str()),
            avatar_url.as_deref(),
            None,
        )
        .await?;
    store
        .upsert_remote_chat(
            &RemoteChatKey::new(endpoint.clone(), PeerType::Group, group.group_id),
            non_empty(group.group_name.as_str()),
        )
        .await?;
    Ok(())
}

/// Build the peer-profile upsert for a single group member: nickname -> `profile_name`, the OneBot
/// avatar URL (or a `constructed_avatar_url` fallback for number-keyed platforms) -> `avatar_url`, and
/// `avatar_hash = None` so change-detection recomputes it. Shared by the bulk per-group batch path
/// ([`OneBotProfileRefreshService::refresh_group_members`]) and the single message-triggered lookup
/// ([`store_group_member_profile`]) so both stay byte-for-byte identical.
fn group_member_peer_upsert(
    endpoint: &Endpoint,
    member: RemoteGroupMemberProfile,
) -> RemotePeerProfileUpsert {
    let user_id = member.user_id.clone();
    let profile_name = non_empty(member.nickname.as_str()).map(str::to_owned);
    let avatar_url = member
        .avatar
        .as_deref()
        .and_then(non_empty)
        .map(str::to_owned)
        .or_else(|| constructed_avatar_url(endpoint.im_type, PeerType::User, &user_id));
    RemotePeerProfileUpsert {
        key: RemotePeerKey::new(endpoint.im_type, PeerType::User, user_id),
        profile_name,
        avatar_url,
        avatar_hash: None,
    }
}

async fn store_group_member_profile(
    store: &SqliteStore,
    endpoint: &Endpoint,
    member: RemoteGroupMemberProfile,
) -> Result<(), StoreError> {
    let upsert = group_member_peer_upsert(endpoint, member);
    store
        .upsert_remote_peer(
            &upsert.key,
            upsert.profile_name.as_deref(),
            upsert.avatar_url.as_deref(),
            upsert.avatar_hash.as_deref(),
        )
        .await?;
    Ok(())
}

fn record_profile_lookup_store_error(
    resolved: &mut ResolvedMessage,
    action: &str,
    error: StoreError,
) {
    resolved.context.record_diagnostic(
        PipelineDiagnosticKind::EnrichmentFailed,
        format!("failed to {action}: {error}"),
    );
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OneBotProfileRefreshReport {
    pub friends_seen: usize,
    pub groups_seen: usize,
    pub group_members_seen: usize,
    pub failures: Vec<OneBotProfileRefreshFailure>,
}

impl OneBotProfileRefreshReport {
    pub fn is_complete_success(&self) -> bool {
        self.failures.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotProfileRefreshFailure {
    pub action: &'static str,
    pub message: String,
}

pub trait OneBotProfileClient: Send + Sync {
    fn get_login_info<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteUserProfile, OneBotProfileClientError>> + Send + 'a>,
    >;

    fn get_friend_list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteUserProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    >;

    fn get_group_list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    >;

    fn get_group_member_list<'a>(
        &'a self,
        group_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    >;
}

pub trait OneBotProfileLookupClient: Send + Sync {
    fn get_user_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        user_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteUserProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;

    fn get_group_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;

    fn get_group_member_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
        user_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;
}

pub trait OneBotProfileLookupEndpointClient: Send + Sync {
    fn lookup_user_info<'a>(
        &'a self,
        action: GetStrangerInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteUserProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;

    fn lookup_group_info<'a>(
        &'a self,
        action: GetGroupInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;

    fn lookup_group_member_info<'a>(
        &'a self,
        action: GetGroupMemberInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    >;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotProfileClientError {
    pub message: String,
}

impl OneBotProfileClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OneBotProfileClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OneBotProfileClientError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotProfileLookupClientError {
    pub message: String,
}

impl OneBotProfileLookupClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OneBotProfileLookupClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OneBotProfileLookupClientError {}

impl OneBotProfileClient for OneBotEndpointClient {
    fn get_login_info<'a>(
        &'a self,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteUserProfile, OneBotProfileClientError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.call(GetLoginInfo)
                .await
                .map(Into::into)
                .map_err(|error| OneBotProfileClientError::new(error.to_string()))
        })
    }

    fn get_friend_list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteUserProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(GetFriendList)
                .await
                .map(|friends| friends.into_iter().map(Into::into).collect())
                .map_err(|error| OneBotProfileClientError::new(error.to_string()))
        })
    }

    fn get_group_list<'a>(
        &'a self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(GetGroupList)
                .await
                .map(|groups| groups.into_iter().map(Into::into).collect())
                .map_err(|error| OneBotProfileClientError::new(error.to_string()))
        })
    }

    fn get_group_member_list<'a>(
        &'a self,
        group_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(GetGroupMemberList {
                group_id: group_id.to_owned(),
                no_cache: true,
            })
            .await
            .map(|members| members.into_iter().map(Into::into).collect())
            .map_err(|error| OneBotProfileClientError::new(error.to_string()))
        })
    }
}

impl<C> OneBotProfileLookupClient for OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + OneBotProfileLookupEndpointClient + Clone + Send + Sync,
{
    fn get_user_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        user_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteUserProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(sender) = self.sender_for_endpoint(endpoint).await else {
                return Err(OneBotProfileLookupClientError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            sender
                .client()
                .lookup_user_info(GetStrangerInfo {
                    user_id: user_id.to_owned(),
                    no_cache: true,
                })
                .await
        })
    }

    fn get_group_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(sender) = self.sender_for_endpoint(endpoint).await else {
                return Err(OneBotProfileLookupClientError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            sender
                .client()
                .lookup_group_info(GetGroupInfo {
                    group_id: group_id.to_owned(),
                    no_cache: true,
                })
                .await
        })
    }

    fn get_group_member_profile<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        group_id: &'a str,
        user_id: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(sender) = self.sender_for_endpoint(endpoint).await else {
                return Err(OneBotProfileLookupClientError::new(format!(
                    "OneBot endpoint {endpoint} is not connected"
                )));
            };
            sender
                .client()
                .lookup_group_member_info(GetGroupMemberInfo {
                    group_id: group_id.to_owned(),
                    user_id: user_id.to_owned(),
                    no_cache: true,
                })
                .await
        })
    }
}

impl OneBotProfileLookupEndpointClient for OneBotEndpointClient {
    fn lookup_user_info<'a>(
        &'a self,
        action: GetStrangerInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteUserProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(action)
                .await
                .map(Into::into)
                .map_err(|error| OneBotProfileLookupClientError::new(error.to_string()))
        })
    }

    fn lookup_group_info<'a>(
        &'a self,
        action: GetGroupInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(action)
                .await
                .map(Into::into)
                .map_err(|error| OneBotProfileLookupClientError::new(error.to_string()))
        })
    }

    fn lookup_group_member_info<'a>(
        &'a self,
        action: GetGroupMemberInfo,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.call(action)
                .await
                .map(Into::into)
                .map_err(|error| OneBotProfileLookupClientError::new(error.to_string()))
        })
    }
}

fn non_empty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::{
        OneBotProfileClient, OneBotProfileClientError, OneBotProfileLookupClient,
        OneBotProfileLookupClientError, OneBotProfileLookupEnricher, OneBotProfileRefreshFailure,
        OneBotProfileRefreshService, RemotePeerRefreshTrigger, store_friend_profile,
        store_group_profile,
    };
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MessageFlags, MessagePart, PeerType, PipelineDiagnosticKind, RemoteChatId,
        RemoteChatKey, RemoteGroupMemberProfile, RemoteGroupProfile, RemotePeerKey,
        RemoteUserProfile, Sender, SourceChat, SourceMessageRef, TelegramDeliveryTarget,
    };
    use crate::store::{CustomEmojiSlotAssignment, SqliteStore};

    #[derive(Clone)]
    struct FakeProfileClient {
        friends: Result<Vec<RemoteUserProfile>, OneBotProfileClientError>,
        groups: Result<Vec<RemoteGroupProfile>, OneBotProfileClientError>,
        group_members:
            HashMap<String, Result<Vec<RemoteGroupMemberProfile>, OneBotProfileClientError>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeProfileClient {
        fn with_data(friends: Vec<RemoteUserProfile>, groups: Vec<RemoteGroupProfile>) -> Self {
            Self {
                friends: Ok(friends),
                groups: Ok(groups),
                group_members: HashMap::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn friend_failure(groups: Vec<RemoteGroupProfile>) -> Self {
            Self {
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
            Box::pin(async move { Ok(friend("10001", "Bot", None)) })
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

    #[derive(Clone, Default)]
    struct FakeProfileLookupClient {
        users: HashMap<String, Result<RemoteUserProfile, OneBotProfileLookupClientError>>,
        groups: HashMap<String, Result<RemoteGroupProfile, OneBotProfileLookupClientError>>,
        members: HashMap<
            (String, String),
            Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>,
        >,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeProfileLookupClient {
        fn with_group(
            mut self,
            group_id: &str,
            response: Result<RemoteGroupProfile, OneBotProfileLookupClientError>,
        ) -> Self {
            self.groups.insert(group_id.to_owned(), response);
            self
        }

        fn with_member(
            mut self,
            group_id: &str,
            user_id: &str,
            response: Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>,
        ) -> Self {
            self.members
                .insert((group_id.to_owned(), user_id.to_owned()), response);
            self
        }

        fn with_user(
            mut self,
            user_id: &str,
            response: Result<RemoteUserProfile, OneBotProfileLookupClientError>,
        ) -> Self {
            self.users.insert(user_id.to_owned(), response);
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl OneBotProfileLookupClient for FakeProfileLookupClient {
        fn get_user_profile<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            user_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<RemoteUserProfile, OneBotProfileLookupClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("get_user_profile:{user_id}"));
                self.users
                    .get(user_id)
                    .cloned()
                    .unwrap_or_else(|| Err(OneBotProfileLookupClientError::new("missing user")))
            })
        }

        fn get_group_profile<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            group_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<RemoteGroupProfile, OneBotProfileLookupClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("get_group_profile:{group_id}"));
                self.groups
                    .get(group_id)
                    .cloned()
                    .unwrap_or_else(|| Err(OneBotProfileLookupClientError::new("missing group")))
            })
        }

        fn get_group_member_profile<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
            group_id: &'a str,
            user_id: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<RemoteGroupMemberProfile, OneBotProfileLookupClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("get_group_member_profile:{group_id}:{user_id}"));
                self.members
                    .get(&(group_id.to_owned(), user_id.to_owned()))
                    .cloned()
                    .unwrap_or_else(|| Err(OneBotProfileLookupClientError::new("missing member")))
            })
        }
    }

    #[derive(Clone, Default)]
    struct FakeRemotePeerRefreshTrigger {
        calls: Arc<Mutex<Vec<RemotePeerKey>>>,
    }

    impl FakeRemotePeerRefreshTrigger {
        fn calls(&self) -> Vec<RemotePeerKey> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RemotePeerRefreshTrigger for FakeRemotePeerRefreshTrigger {
        fn trigger_remote_peer_refresh(&self, key: RemotePeerKey) {
            self.calls.lock().unwrap().push(key);
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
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

    fn group_without_avatar(group_id: &str, group_name: &str) -> RemoteGroupProfile {
        RemoteGroupProfile {
            group_id: group_id.to_owned(),
            group_name: group_name.to_owned(),
            avatar: None,
        }
    }

    #[tokio::test]
    async fn store_profile_constructs_qq_avatar_url_only_when_onebot_omits_it() {
        let store = migrated_store().await;
        let qq = Endpoint::new(ImType::Qq, "10001");

        // QQ friend without an avatar -> construct the public q.qlogo.cn URL from the number
        // (NapCat does not return one).
        store_friend_profile(
            &store,
            &qq,
            RemoteUserProfile {
                user_id: "10086".to_owned(),
                nickname: "NoAvatar".to_owned(),
                remark: None,
                avatar: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10086"))
                .await
                .unwrap()
                .unwrap()
                .avatar_url
                .as_deref(),
            Some("https://q.qlogo.cn/headimg_dl?dst_uin=10086&spec=140")
        );

        // QQ friend WITH an avatar -> keep the OneBot one (construction is only a fallback).
        store_friend_profile(&store, &qq, friend("10087", "HasAvatar", None))
            .await
            .unwrap();
        assert_eq!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10087"))
                .await
                .unwrap()
                .unwrap()
                .avatar_url
                .as_deref(),
            Some("https://example.com/10087.png")
        );

        // QQ group without an avatar -> construct the p.qlogo.cn group URL.
        store_group_profile(&store, &qq, group_without_avatar("42", "Alpha"))
            .await
            .unwrap();
        assert_eq!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"))
                .await
                .unwrap()
                .unwrap()
                .avatar_url
                .as_deref(),
            Some("https://p.qlogo.cn/gh/42/42/0")
        );

        // WeChat friend without an avatar -> nothing to construct (content-addressed URL only comes
        // from the OneBot).
        let wx = Endpoint::new(ImType::WeChat, "wxid_self");
        store_friend_profile(
            &store,
            &wx,
            RemoteUserProfile {
                user_id: "wxid_x".to_owned(),
                nickname: "WxNoAvatar".to_owned(),
                remark: None,
                avatar: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(
                    ImType::WeChat,
                    PeerType::User,
                    "wxid_x"
                ))
                .await
                .unwrap()
                .unwrap()
                .avatar_url,
            None
        );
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

    fn remote_group_message(group_id: &str, sender_id: &str, sender_name: &str) -> BridgeMessage {
        let chat = RemoteChatKey::new(endpoint(), PeerType::Group, group_id);
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat.clone()),
            sender: Sender::remote(
                RemotePeerKey::new(chat.endpoint.im_type, PeerType::User, sender_id),
                sender_name,
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text("hello")],
            flags: MessageFlags::default(),
        }
    }

    fn remote_private_message(user_id: &str, sender_name: &str) -> BridgeMessage {
        let chat = RemoteChatKey::new(endpoint(), PeerType::User, user_id);
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat.clone()),
            sender: Sender::remote(
                RemotePeerKey::new(chat.endpoint.im_type, PeerType::User, user_id),
                sender_name,
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text("hello")],
            flags: MessageFlags::default(),
        }
    }

    fn resolved_message(message: BridgeMessage) -> crate::domain::ResolvedMessage {
        IngestedMessage::new(BridgeDirection::RemoteToTelegram, message).into_resolved(
            crate::domain::ResolvedStage {
                remote_chat_id: RemoteChatId(7),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                }),
                reply_to: None,
                display: DisplayContext::default(),
            },
        )
    }

    #[tokio::test]
    async fn profile_lookup_enricher_refreshes_missing_group_and_sender_avatars() {
        let store = migrated_store().await;
        let client = FakeProfileLookupClient::default()
            .with_group("42", Ok(group("42", "Alpha Group")))
            .with_member(
                "42",
                "10003",
                Ok(group_member("42", "10003", "Bob", Some("Bob Card"))),
            );
        let refresh_trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone())
            .with_refresh_trigger(refresh_trigger.clone());

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert_eq!(
            client.calls(),
            vec!["get_group_profile:42", "get_group_member_profile:42:10003"]
        );
        assert_eq!(
            refresh_trigger.calls(),
            vec![
                RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
            ]
        );

        let group_peer = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(group_peer.profile_name.as_deref(), Some("Alpha Group"));
        assert_eq!(
            group_peer.avatar_url.as_deref(),
            Some("https://example.com/group-42.png")
        );

        let member_peer = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(member_peer.profile_name.as_deref(), Some("Bob"));
        assert_eq!(
            member_peer.avatar_url.as_deref(),
            Some("https://example.com/member-10003.png")
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_refreshes_missing_private_sender_avatar() {
        let store = migrated_store().await;
        let client = FakeProfileLookupClient::default()
            .with_user("10003", Ok(friend("10003", "Bob", Some("Bob Remark"))));
        let refresh_trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone())
            .with_refresh_trigger(refresh_trigger.clone());

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_private_message("10003", "Bob")))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert_eq!(client.calls(), vec!["get_user_profile:10003"]);
        assert_eq!(
            refresh_trigger.calls(),
            vec![RemotePeerKey::new(ImType::Qq, PeerType::User, "10003")]
        );
        let peer = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peer.profile_name.as_deref(), Some("Bob"));
        assert_eq!(
            peer.avatar_url.as_deref(),
            Some("https://example.com/10003.png")
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_skips_profiles_that_already_have_avatar_url() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone());

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert!(client.calls().is_empty());
    }

    #[tokio::test]
    async fn profile_lookup_enricher_triggers_refresh_for_sender_with_avatar_even_without_lookup() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone())
            .with_refresh_trigger(trigger.clone())
            .with_custom_emoji_badging(true);

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert!(client.calls().is_empty(), "no profile RPC should fire");
        assert_eq!(
            trigger.calls(),
            vec![RemotePeerKey::new(ImType::Qq, PeerType::User, "10003")],
            "refresh trigger must fire so custom emoji badge can be created"
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_lazily_badges_management_routed_group() {
        // A complete-profile group whose chat is management-routed (no direct link, archive-less
        // endpoint) lacks its header badge → the chat branch triggers a per-peer refresh for the
        // GROUP key, alongside the sender's own lazy-badge trigger.
        let store = migrated_store().await;
        let group_key = RemotePeerKey::new(ImType::Qq, PeerType::Group, "42");
        store
            .upsert_remote_peer(
                &group_key,
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint(), PeerType::Group, "42"),
                Some("Alpha"),
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone())
            .with_refresh_trigger(trigger.clone())
            .with_custom_emoji_badging(true);

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert!(client.calls().is_empty(), "no profile RPC should fire");
        assert_eq!(
            trigger.calls(),
            vec![
                group_key,
                RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
            ],
            "the management-routed group must get a badge refresh alongside the sender"
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_skips_group_badging_without_management_surface() {
        // The same complete-profile group, but its chat is direct-linked → the header (the badge's
        // one render surface) never shows, so no group refresh fires; only the sender's does.
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        let remote_chat_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(endpoint(), PeerType::Group, "42"),
                Some("Alpha"),
            )
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone())
            .with_refresh_trigger(trigger.clone())
            .with_custom_emoji_badging(true);

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert_eq!(
            trigger.calls(),
            vec![RemotePeerKey::new(ImType::Qq, PeerType::User, "10003")],
            "a linked group has no badge surface — only the sender refresh fires"
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_skips_badging_trigger_when_sender_already_has_a_slot() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        let sender_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10003");
        let sender_peer_id = store
            .upsert_remote_peer(
                &sender_key,
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        // The sender already has a custom-emoji badge → no re-trigger (avoids the recurring QQ
        // avatar re-download).
        let set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 1,
                remote_peer_id: sender_peer_id,
                set_id: set.id,
                set_slot_index: 0,
                avatar_hash: "hash".to_owned(),
                custom_emoji_id: "emoji".to_owned(),
            })
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let trigger = FakeRemotePeerRefreshTrigger::default();
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone())
            .with_refresh_trigger(trigger.clone())
            .with_custom_emoji_badging(true);

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert!(client.calls().is_empty(), "no profile RPC should fire");
        assert!(
            trigger.calls().is_empty(),
            "an already-badged sender must NOT re-trigger a refresh"
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_skips_badging_trigger_when_custom_emoji_disabled() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default();
        let trigger = FakeRemotePeerRefreshTrigger::default();
        // Badging disabled (default): a complete-profile sender must NOT trigger any refresh, so a
        // non-custom-emoji deployment never pays the per-message peer refresh.
        let enricher = OneBotProfileLookupEnricher::new(store, client.clone())
            .with_refresh_trigger(trigger.clone());

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert!(client.calls().is_empty(), "no profile RPC should fire");
        assert!(
            trigger.calls().is_empty(),
            "custom emoji disabled → no lazy badging trigger"
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_refetches_group_with_avatar_but_no_name() {
        let store = migrated_store().await;
        // The bug scenario: the group already has an avatar cached but no name (the avatar arrived
        // earlier while `group_name` came back empty). Keying the lookup on the avatar alone would
        // skip it forever; it must still fire to fetch the name.
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                None,
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        // Sender already resolved (has an avatar) so only the group path is exercised.
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default().with_group("42", Ok(group("42", "Alpha")));
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone());

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(enriched.context.diagnostics().is_empty());
        assert_eq!(client.calls(), vec!["get_group_profile:42"]);
        let group_peer = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(group_peer.profile_name.as_deref(), Some("Alpha"));
    }

    #[tokio::test]
    async fn profile_lookup_enricher_throttles_repeated_unnamed_group_lookups() {
        let store = migrated_store().await;
        // Sender already resolved so only the group path is exercised.
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        // The group stays nameless even after a lookup (OneBot returns an empty group_name), so
        // without throttling every message would re-fetch. The rate limit must collapse repeated
        // messages within the window to a single lookup.
        let client = FakeProfileLookupClient::default().with_group(
            "42",
            Ok(RemoteGroupProfile {
                group_id: "42".to_owned(),
                group_name: String::new(),
                avatar: None,
            }),
        );
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone());

        for _ in 0..3 {
            let _ = enricher
                .enrich_resolved(resolved_message(remote_group_message(
                    "42", "10003", "Bob Card",
                )))
                .await;
        }

        assert_eq!(client.calls(), vec!["get_group_profile:42"]);
    }

    #[tokio::test]
    async fn profile_lookup_enricher_zero_throttle_allows_repeated_lookups() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"),
                Some("Bob"),
                Some("https://example.com/bob.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default().with_group(
            "42",
            Ok(RemoteGroupProfile {
                group_id: "42".to_owned(),
                group_name: String::new(),
                avatar: None,
            }),
        );
        // A zero throttle disables rate-limiting: every message re-fetches the still-incomplete
        // profile.
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone())
            .with_chat_lookup_throttle(std::time::Duration::ZERO);

        for _ in 0..3 {
            let _ = enricher
                .enrich_resolved(resolved_message(remote_group_message(
                    "42", "10003", "Bob Card",
                )))
                .await;
        }

        assert_eq!(
            client.calls(),
            vec![
                "get_group_profile:42",
                "get_group_profile:42",
                "get_group_profile:42"
            ]
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_throttles_repeated_avatarless_sender_lookups() {
        let store = migrated_store().await;
        // The group is already fully resolved, so only the SENDER path is exercised.
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        // The sender lookup keeps failing, so the sender's avatar_url never gets populated and it
        // stays "incomplete". Without throttling every message would re-fire get_group_member_profile;
        // the rate limit must collapse repeated messages within the window to a single lookup.
        let client = FakeProfileLookupClient::default().with_member(
            "42",
            "10003",
            Err(OneBotProfileLookupClientError::new("member api failed")),
        );
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone());

        for _ in 0..3 {
            let _ = enricher
                .enrich_resolved(resolved_message(remote_group_message(
                    "42", "10003", "Bob Card",
                )))
                .await;
        }

        assert_eq!(client.calls(), vec!["get_group_member_profile:42:10003"]);
    }

    #[tokio::test]
    async fn profile_lookup_enricher_zero_throttle_allows_repeated_sender_lookups() {
        let store = migrated_store().await;
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::Group, "42"),
                Some("Alpha"),
                Some("https://example.com/group.png"),
                None,
            )
            .await
            .unwrap();
        let client = FakeProfileLookupClient::default().with_member(
            "42",
            "10003",
            Err(OneBotProfileLookupClientError::new("member api failed")),
        );
        // Zero throttle disables the rate limit: this proves the sender genuinely stays incomplete
        // and WOULD re-fire on every message — so the throttle (not a false "now complete") is what
        // collapses the lookups in the test above.
        let enricher = OneBotProfileLookupEnricher::new(store.clone(), client.clone())
            .with_chat_lookup_throttle(std::time::Duration::ZERO);

        for _ in 0..3 {
            let _ = enricher
                .enrich_resolved(resolved_message(remote_group_message(
                    "42", "10003", "Bob Card",
                )))
                .await;
        }

        assert_eq!(
            client.calls(),
            vec![
                "get_group_member_profile:42:10003",
                "get_group_member_profile:42:10003",
                "get_group_member_profile:42:10003"
            ]
        );
    }

    #[tokio::test]
    async fn profile_lookup_enricher_records_diagnostic_when_lookup_fails() {
        let store = migrated_store().await;
        let client = FakeProfileLookupClient::default()
            .with_group("42", Ok(group_without_avatar("42", "Alpha Group")))
            .with_member(
                "42",
                "10003",
                Err(OneBotProfileLookupClientError::new("member api failed")),
            );
        let enricher = OneBotProfileLookupEnricher::new(store, client);

        let enriched = enricher
            .enrich_resolved(resolved_message(remote_group_message(
                "42", "10003", "Bob Card",
            )))
            .await;

        assert!(
            enriched
                .context
                .diagnostics()
                .iter()
                .any(
                    |diagnostic| diagnostic.kind == PipelineDiagnosticKind::EnrichmentFailed
                        && diagnostic.message.contains("member api failed")
                )
        );
    }

    #[tokio::test]
    async fn refresh_endpoint_upserts_friends_and_groups() {
        let store = migrated_store().await;
        let client = FakeProfileClient::with_data(
            vec![friend("10002", "Alice", Some("Alice Remark"))],
            vec![group("42", "Alpha Group")],
        )
        .with_group_members(
            "42",
            Ok(vec![group_member("42", "10003", "Bob", Some("Bob Card"))]),
        );
        let service = OneBotProfileRefreshService::new(store.clone(), client.clone());

        let report = service.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(report.friends_seen, 1);
        assert_eq!(report.groups_seen, 1);
        assert_eq!(report.group_members_seen, 1);
        assert!(report.is_complete_success());
        assert_eq!(
            client.calls(),
            vec![
                "get_friend_list",
                "get_group_list",
                "get_group_member_list:42"
            ]
        );

        let friend_row: (String, String, String) = sqlx::query_as(
            r#"
            SELECT rp.profile_name, rp.avatar_url, rc.display_name
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rp.peer_type = 'user' AND rp.remote_id = '10002'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(friend_row.0, "Alice");
        assert_eq!(friend_row.1, "https://example.com/10002.png");
        assert_eq!(friend_row.2, "Alice Remark");

        let group_row: (String, String, String) = sqlx::query_as(
            r#"
            SELECT rp.profile_name, rp.avatar_url, rc.display_name
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rp.peer_type = 'group' AND rp.remote_id = '42'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(group_row.0, "Alpha Group");
        assert_eq!(group_row.1, "https://example.com/group-42.png");
        assert_eq!(group_row.2, "Alpha Group");

        let member = store
            .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10003"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(member.profile_name.as_deref(), Some("Bob"));
        assert_eq!(
            member.avatar_url.as_deref(),
            Some("https://example.com/member-10003.png")
        );
    }

    #[tokio::test]
    async fn refresh_endpoint_skips_oversized_entry_and_keeps_going() {
        let store = migrated_store().await;
        let oversized = "9".repeat(300); // over the persistence component cap
        // A roster with one oversized friend id before a valid friend and a valid group: the
        // oversized entry must be skipped (recorded as a failure), not abort the whole refresh.
        let client = FakeProfileClient::with_data(
            vec![
                friend(&oversized, "Evil", None),
                friend("10002", "Alice", Some("Alice Remark")),
            ],
            vec![group("42", "Alpha Group")],
        )
        .with_group_members("42", Ok(Vec::new()));
        let service = OneBotProfileRefreshService::new(store.clone(), client);

        let report = service.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(report.friends_seen, 1, "the valid friend still stored");
        assert_eq!(
            report.groups_seen, 1,
            "the group after the bad friend still ran"
        );
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].action, "store_friend");
        assert!(report.failures[0].message.contains("oversized"));
        // The report must NOT copy the full oversized id (memory amplification): only a bounded
        // prefix + byte length.
        assert!(
            report.failures[0].message.len() < oversized.len(),
            "failure message should be bounded, not echo the full id: {}",
            report.failures[0].message
        );
        assert!(report.failures[0].message.contains("300 bytes"));

        // The oversized id was never persisted; the valid friend was.
        assert!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, &oversized))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10002"))
                .await
                .unwrap()
                .is_some()
        );
    }

    /// An oversized endpoint id (rotating X-Self-ID) dooms every chat write, so the refresh bails
    /// up front with a single endpoint-level failure and persists nothing — it must NOT be
    /// misreported as a per-friend skip or partially persist the roster.
    #[tokio::test]
    async fn refresh_endpoint_bails_on_oversized_endpoint_id() {
        let store = migrated_store().await;
        let oversized_endpoint = "9".repeat(300);
        let client = FakeProfileClient::with_data(
            vec![friend("10002", "Alice", None)],
            vec![group("42", "Alpha Group")],
        );
        let calls = client.clone();
        let service = OneBotProfileRefreshService::new(store.clone(), client);

        let report = service
            .refresh_endpoint(&Endpoint::new(ImType::Qq, &oversized_endpoint))
            .await
            .unwrap();

        assert_eq!(report.friends_seen, 0);
        assert_eq!(report.groups_seen, 0);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].action, "endpoint");
        // Bailed before any roster fetch.
        assert!(
            calls.calls().is_empty(),
            "no list calls: {:?}",
            calls.calls()
        );
        // Nothing persisted for the valid friend either.
        assert!(
            store
                .remote_peer_by_key(&RemotePeerKey::new(ImType::Qq, PeerType::User, "10002"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn refresh_endpoint_keeps_going_when_one_profile_call_fails() {
        let store = migrated_store().await;
        let service = OneBotProfileRefreshService::new(
            store.clone(),
            FakeProfileClient::friend_failure(vec![group("42", "Alpha Group")])
                .with_group_members("42", Ok(Vec::new())),
        );

        let report = service.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(report.friends_seen, 0);
        assert_eq!(report.groups_seen, 1);
        assert_eq!(
            report.failures,
            vec![OneBotProfileRefreshFailure {
                action: "get_friend_list",
                message: "friend list failed".to_owned(),
            }]
        );

        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rp.peer_type = 'group' AND rp.remote_id = '42'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn refresh_endpoint_keeps_going_when_group_member_list_fails() {
        let store = migrated_store().await;
        let client = FakeProfileClient::with_data(Vec::new(), vec![group("42", "Alpha Group")])
            .with_group_members(
                "42",
                Err(OneBotProfileClientError::new("member list failed")),
            );
        let service = OneBotProfileRefreshService::new(store.clone(), client);

        let report = service.refresh_endpoint(&endpoint()).await.unwrap();

        assert_eq!(report.groups_seen, 1);
        assert_eq!(report.group_members_seen, 0);
        assert_eq!(
            report.failures,
            vec![OneBotProfileRefreshFailure {
                action: "get_group_member_list",
                message: "group 42: member list failed".to_owned(),
            }]
        );

        let group_count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM remote_chat rc
            JOIN remote_peer rp ON rp.id = rc.remote_peer_id
            WHERE rp.peer_type = 'group' AND rp.remote_id = '42'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(group_count, 1);
    }
}
