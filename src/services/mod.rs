//! Business services: profile resolution, avatar fetching, media enrichment,
//! custom emoji management, and image transcoding.

pub mod avatar;
pub mod custom_emoji;
mod hash;
pub mod media;
pub mod mp4;
pub mod pending_self_send;
pub mod profile;
pub mod refresh;
pub mod rules;
pub mod ssrf;
pub mod timing;
pub mod transcode;
pub mod transcode_cache;

pub use avatar::{
    AvatarFetchError, AvatarFetcher, AvatarRefreshError, AvatarRefreshFailure,
    AvatarRefreshOptions, AvatarRefreshOptionsError, AvatarRefreshOutcome, AvatarRefreshReport,
    AvatarRefreshService, DEFAULT_AVATAR_REFRESH_CONCURRENCY,
    DEFAULT_AVATAR_REFRESH_REQUEST_INTERVAL, DEFAULT_MAX_AVATAR_BYTES, HttpAvatarFetcher,
    avatar_bytes_hash, avatar_perceptual_hash,
};
pub(crate) use avatar::{build_ssrf_guarded_http_client, guarded_fetch_to_vec};
pub use custom_emoji::{
    AlertDispatchOutcome, AvatarCustomEmojiPublisher, CustomEmojiAlertError, CustomEmojiAlertSink,
    CustomEmojiAssetPublishRequest, CustomEmojiAssetPublisher, CustomEmojiAvatarAsset,
    CustomEmojiAvatarRenderError, CustomEmojiAvatarRenderer, CustomEmojiMisplacedSlot,
    CustomEmojiPublishError, CustomEmojiPublishGuard, CustomEmojiPublishReceipt,
    CustomEmojiPublishRequest, CustomEmojiPublisher, CustomEmojiPurgeError,
    CustomEmojiPurgeFailure, CustomEmojiPurgeReport, CustomEmojiPurger, CustomEmojiRefreshFailure,
    CustomEmojiRefreshOptions, CustomEmojiRefreshOptionsError, CustomEmojiRefreshReport,
    CustomEmojiRefreshService, CustomEmojiSetDeleteError, CustomEmojiSetDeleteOutcome,
    CustomEmojiSetDeleter, CustomEmojiSetLayout, CustomEmojiSetName, CustomEmojiSetReadError,
    CustomEmojiSetReader, CustomEmojiSetReconciliation, CustomEmojiSetSummary,
    CustomEmojiSetVerification, CustomEmojiSetVerifier, CustomEmojiSlotClaimants,
    CustomEmojiSlotClaims, CustomEmojiSlotClaimsError, CustomEmojiSlotLocation,
    CustomEmojiSlotPlanError, CustomEmojiSlotPlanner, CustomEmojiUnsealOutcome,
    CustomEmojiVerifyError, DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE, DEFAULT_CUSTOM_EMOJI_REFRESH_LIMIT,
    DEFAULT_CUSTOM_EMOJI_REQUEST_INTERVAL, OperatorAlert, OperatorAlertKind,
    SerializedCustomEmojiAssetPublisher, StoreCustomEmojiPurger, StoreCustomEmojiSetVerifier,
    TELEGRAM_CUSTOM_EMOJI_SET_CAPACITY, UnavailableCustomEmojiPurger,
    UnavailableCustomEmojiSetVerifier, dispatch_operator_alerts, reconcile_custom_emoji_set,
};
pub use media::{
    ChainedResolvedMessageEnricher, DEFAULT_STICKER_GIF_FPS, DEFAULT_STICKER_GIF_MAX_SIDE,
    DEFAULT_TELEGRAM_MEDIA_CONCURRENCY, DEFAULT_TELEGRAM_MEDIA_DOWNLOAD_TIMEOUT,
    DEFAULT_TELEGRAM_MEDIA_MAX_DOWNLOAD_BYTES, DEFAULT_TELEGRAM_MEDIA_REQUEST_INTERVAL,
    MAX_STICKER_GIF_SIDE, NoopResolvedMessageEnricher, ResolvedMessageEnricher,
    TelegramMediaClient, TelegramMediaClientError, TelegramMediaEnricher,
    TelegramMediaEnricherOptions, TelegramMediaEnricherOptionsError,
};
pub use pending_self_send::PendingSelfSend;
pub use profile::{
    DEFAULT_CHAT_PROFILE_LOOKUP_THROTTLE, NoopRemotePeerRefreshTrigger, OneBotProfileClient,
    OneBotProfileClientError, OneBotProfileLookupClient, OneBotProfileLookupClientError,
    OneBotProfileLookupEndpointClient, OneBotProfileLookupEnricher, OneBotProfileRefreshFailure,
    OneBotProfileRefreshReport, OneBotProfileRefreshService, RemotePeerRefreshTrigger,
};
pub use refresh::{
    DEFAULT_ENDPOINT_AVATAR_REFRESH_LIMIT, EndpointProfileRefreshJob, EndpointProfileRefreshReport,
    EndpointProfileRefreshRunner, EndpointRefreshRunError, EndpointRefreshTarget,
    NoCustomEmojiPublisher, OneBotEndpointProfileRefreshRunner, RemotePeerRefreshJob,
    RemotePeerRefreshReport, SpawnRemotePeerRefreshTrigger,
    UnavailableEndpointProfileRefreshRunner,
};
pub use rules::{
    NoopResolvedMessagePolicy, RemoteSenderRule, RemoteSenderRuleAction, RemoteSenderRuleSet,
    ResolvedMessagePolicy, ResolvedMessagePolicyOutcome,
};
pub use ssrf::SsrfPolicy;
pub use timing::{StageSpan, StageTimer, StageTimingPolicy};
