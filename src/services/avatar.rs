use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::time::sleep;

use super::hash::fnv1a64_tagged_hex;
use super::ssrf::SsrfPolicy;
use crate::domain::{Endpoint, ImType, PeerType, RemotePeerId};
use crate::store::{SqliteStore, StoreError, StoredRemotePeer};

pub const DEFAULT_MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
pub const DEFAULT_AVATAR_REFRESH_CONCURRENCY: usize = 4;
pub const DEFAULT_AVATAR_REFRESH_REQUEST_INTERVAL: Duration = Duration::from_millis(100);

pub const DEFAULT_AVATAR_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_AVATAR_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_AVATAR_MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone)]
pub struct AvatarRefreshService<F> {
    store: SqliteStore,
    fetcher: F,
    options: AvatarRefreshOptions,
}

impl<F> AvatarRefreshService<F> {
    pub fn new(store: SqliteStore, fetcher: F) -> Self {
        Self {
            store,
            fetcher,
            options: AvatarRefreshOptions::default(),
        }
    }

    pub fn with_options(mut self, options: AvatarRefreshOptions) -> Self {
        self.options = options;
        self
    }
}

impl<F> AvatarRefreshService<F>
where
    F: AvatarFetcher,
{
    pub async fn refresh_candidates(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<AvatarRefreshReport, StoreError> {
        let peers = self
            .store
            .list_remote_peers_with_avatar_url(limit, offset)
            .await?;
        self.refresh_peers(peers).await
    }

    pub async fn refresh_endpoint_candidates(
        &self,
        endpoint: &Endpoint,
        limit: u64,
        offset: u64,
    ) -> Result<AvatarRefreshReport, StoreError> {
        let peers = self
            .store
            .list_remote_peers_with_avatar_url_for_endpoint(endpoint, limit, offset)
            .await?;
        self.refresh_peers(peers).await
    }

    pub async fn refresh_im_type_candidates(
        &self,
        im_type: ImType,
        limit: u64,
        offset: u64,
    ) -> Result<AvatarRefreshReport, StoreError> {
        let peers = self
            .store
            .list_remote_peers_with_avatar_url_for_im_type(im_type, limit, offset)
            .await?;
        self.refresh_peers(peers).await
    }

    async fn refresh_peers(
        &self,
        peers: Vec<StoredRemotePeer>,
    ) -> Result<AvatarRefreshReport, StoreError> {
        let mut report = AvatarRefreshReport {
            checked: peers.len(),
            ..AvatarRefreshReport::default()
        };
        let mut peers = peers.into_iter();
        let mut pending = FuturesUnordered::new();
        let mut launched = 0usize;

        loop {
            while pending.len() < self.options.max_concurrent_downloads {
                let Some(peer) = peers.next() else {
                    break;
                };
                if launched > 0 && !self.options.request_interval.is_zero() {
                    sleep(self.options.request_interval).await;
                }
                launched += 1;
                pending.push(self.refresh_peer(peer));
            }

            let Some(result) = pending.next().await else {
                break;
            };
            match result {
                Ok(outcome) => report.record(outcome),
                Err(AvatarRefreshError::Fetch(failure)) => report.failures.push(failure),
                Err(AvatarRefreshError::Store(error)) => return Err(error),
            }
        }

        Ok(report)
    }

    pub async fn refresh_stored_peer(
        &self,
        peer: StoredRemotePeer,
    ) -> Result<AvatarRefreshReport, StoreError> {
        let mut report = AvatarRefreshReport {
            checked: 1,
            ..AvatarRefreshReport::default()
        };
        match self.refresh_peer(peer).await {
            Ok(outcome) => report.record(outcome),
            Err(AvatarRefreshError::Fetch(failure)) => report.failures.push(failure),
            Err(AvatarRefreshError::Store(error)) => return Err(error),
        }
        Ok(report)
    }

    pub async fn refresh_peer(
        &self,
        peer: StoredRemotePeer,
    ) -> Result<AvatarRefreshOutcome, AvatarRefreshError> {
        let Some(stored_url) = peer.avatar_url.as_deref() else {
            return Ok(AvatarRefreshOutcome::MissingUrl {
                remote_peer_id: peer.id,
            });
        };
        let fetch_url = stored_url.trim();
        if fetch_url.is_empty() {
            return Ok(AvatarRefreshOutcome::MissingUrl {
                remote_peer_id: peer.id,
            });
        }

        // A content-addressed avatar URL (WeChat: the `ver_1/<token>` changes when the avatar does)
        // IS the change signal, so we key change-detection on the URL and skip the download entirely
        // — the custom-emoji publisher fetches the bytes itself, and only when it actually
        // re-publishes (i.e. when this fingerprint changed). An identity-addressed URL (QQ, keyed by
        // the account number) never changes on an avatar update, so there we must download and
        // content-hash to notice a change.
        let avatar_hash = if avatar_url_is_version_key(peer.key.im_type) {
            url_avatar_fingerprint(fetch_url)
        } else {
            let bytes = match self.fetcher.fetch_avatar(fetch_url).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    // A failed fetch still counts as a check: without advancing the rotation
                    // cursor, a page full of permanently dead URLs would stay stalest forever
                    // and starve every other peer out of the refresh.
                    self.store
                        .touch_remote_peer_avatar_checked_at(peer.id)
                        .await
                        .map_err(AvatarRefreshError::Store)?;
                    return Err(AvatarRefreshError::Fetch(AvatarRefreshFailure {
                        remote_peer_id: peer.id,
                        avatar_url: fetch_url.to_owned(),
                        message: error.message,
                    }));
                }
            };
            avatar_perceptual_hash(&bytes)
        };

        if avatar_fingerprint_matches(peer.avatar_hash.as_deref(), &avatar_hash) {
            self.store
                .touch_remote_peer_avatar_checked_at(peer.id)
                .await
                .map_err(AvatarRefreshError::Store)?;
            return Ok(AvatarRefreshOutcome::Unchanged {
                remote_peer_id: peer.id,
                avatar_hash,
            });
        }

        let updated = self
            .store
            .update_remote_peer_avatar_hash_if_url(peer.id, stored_url, &avatar_hash)
            .await
            .map_err(AvatarRefreshError::Store)?;

        if updated {
            Ok(AvatarRefreshOutcome::Changed {
                remote_peer_id: peer.id,
                avatar_hash,
            })
        } else {
            Ok(AvatarRefreshOutcome::StaleUrl {
                remote_peer_id: peer.id,
                avatar_hash,
            })
        }
    }
}

pub fn avatar_bytes_hash(bytes: &[u8]) -> String {
    fnv1a64_tagged_hex(bytes)
}

/// QQ avatar image size requested from the public endpoint.
///
/// Must be ≥ the 100px custom-emoji badge ([`super::custom_emoji::DEFAULT_CUSTOM_EMOJI_AVATAR_SIZE`])
/// so the badge downscales rather than upscales. NOT 640 or 0: the largest specs collapse to QQ's
/// **default-penguin placeholder** for any account whose avatar was not generated at that size (very
/// common — older or low-res uploads). Two distinct real accounts return a byte-identical penguin at
/// `spec=640` but their real avatars at `spec=140/100`. The legacy `q1.qlogo.cn/g?b=qq&nk=&s=N`
/// endpoint is byte-identical to this one at the same size, so switching endpoints does not help —
/// only the size does. 140 is the smallest standard QQ tier ≥ 100 (tiers: 40/41/100/140/640/0).
///
/// This is pinned by the badge render size, not a config knob: there is exactly one correct value, and
/// exposing it would let an operator set 640 again and reintroduce the penguin. If the badge size ever
/// grows, derive this from it (`max(140, …)`) rather than adding a separate knob to keep in sync.
const QQ_AVATAR_SPEC: u32 = 140;

/// Build the canonical avatar URL for a peer when the IM platform exposes a public, number-keyed
/// avatar endpoint but the OneBot does not hand one over.
///
/// QQ via NapCat is exactly this case: NapCat deliberately omits an avatar field (NapNeko/NapCatQQ
/// discussion #1379) and points clients at QQ's public endpoints instead. The returned URL is
/// **identity-addressed** (keyed by the QQ/group number), so it is STABLE even when the user changes
/// their avatar — QQ change-detection must therefore rely on the downloaded content fingerprint, not
/// the URL. WeChat avatars are **content-addressed** URLs the OneBot passes through (the token in
/// `wx.qlogo.cn/mmhead/ver_1/<token>/0` changes when the avatar changes), so there is nothing to
/// construct and this returns `None` — the caller keeps the provided URL.
pub fn constructed_avatar_url(im_type: ImType, peer_type: PeerType, id: &str) -> Option<String> {
    match im_type {
        ImType::Qq => Some(match peer_type {
            PeerType::User => {
                format!("https://q.qlogo.cn/headimg_dl?dst_uin={id}&spec={QQ_AVATAR_SPEC}")
            }
            PeerType::Group => format!("https://p.qlogo.cn/gh/{id}/{id}/0"),
        }),
        ImType::WeChat => None,
    }
}

/// Whether a platform's avatar URL is a **content-addressed version key** (changes when the avatar
/// changes) rather than **identity-addressed** (keyed by the account number, stable across changes).
///
/// WeChat URLs (`wx.qlogo.cn/mmhead/ver_1/<token>/0`) are content-addressed and passed through by the
/// OneBot — WeChat itself detects avatar changes by comparing these URLs. QQ URLs are built from the
/// number ([`constructed_avatar_url`]) and never change on an avatar update. When the URL is the
/// version key we skip the download and key change-detection on the URL ([`url_avatar_fingerprint`]);
/// otherwise we must download and content-hash.
fn avatar_url_is_version_key(im_type: ImType) -> bool {
    match im_type {
        ImType::WeChat => true,
        ImType::Qq => false,
    }
}

/// The stable, content-addressed portion of a version-key avatar URL: the **path only**, with the
/// scheme, host/authority, and any `?query`/`#fragment` stripped.
///
/// WeChat's OneBot hands the SAME unchanged avatar back under DRIFTING URL strings across refreshes —
/// `http://` vs `https://` (observed live: ~1900 vs ~7100 of the same `wx.qlogo.cn/mmhead` avatars)
/// and rotating CDN mirrors (`wx`/`wx2`/`thirdwx.qlogo.cn`, `wework.qpic.cn`, `mmhead.*.wechat.com`).
/// The path token (`/mmhead/ver_1/<token>/0`) is WeChat's actual content key — identical across every
/// mirror and scheme for one image, and changing IFF the avatar changes. Keying on the path alone
/// therefore converges (an unchanged avatar stops re-reporting "changed") while still catching real
/// changes. A non-URL string (no `://`, or no path) is returned verbatim — nothing to normalize.
fn version_key_avatar_path(url: &str) -> &str {
    let trimmed = url.trim();
    let Some((_, after_scheme)) = trimmed.split_once("://") else {
        return trimmed;
    };
    let Some(slash) = after_scheme.find('/') else {
        return trimmed;
    };
    let path = &after_scheme[slash..];
    let end = path.find(['?', '#']).unwrap_or(path.len());
    &path[..end]
}

/// Change-detection fingerprint derived from a content-addressed avatar URL — no download needed: the
/// URL path is the version key, so equal paths mean the same avatar. Keys on
/// [`version_key_avatar_path`] (NOT the raw URL) so the OneBot's scheme/CDN-mirror drift does not
/// masquerade as an avatar change (it previously did — every WeChat refresh re-reported ~500 spurious
/// "changed" forever). Tagged `url:` to distinguish it from the pixel dHash (`dhash:`) and the
/// raw-byte fallback (`fnv1a64:`); [`avatar_fingerprint_matches`] compares non-dHash fingerprints
/// (like this one) for exact equality, which is exactly right here.
///
/// NOTE: this normalization changes the fingerprint format, so the first refresh after deploy re-reports
/// every already-stored WeChat peer as "changed" once (old `url:<full-url>` != new `url:<path>`), then
/// converges. Harmless: WeChat is URL-keyed (no download), and re-publish is gated elsewhere.
fn url_avatar_fingerprint(url: &str) -> String {
    format!("url:{}", version_key_avatar_path(url))
}

/// Stable per-image fingerprint for avatar change-detection.
///
/// Avatar CDNs (e.g. WeChat's `wx.qlogo.cn`) re-encode the JPEG on **every** request, so the raw
/// bytes — and even the exact decoded pixels — differ on each fetch although the avatar is
/// unchanged. Hashing the bytes therefore reports a spurious "changed" every refresh and re-publishes
/// the custom emoji endlessly. A perceptual hash (8×8 grayscale dHash) is invariant to that
/// re-compression: the heavy downscale averages the compression noise away (empirically the hash is
/// byte-for-byte identical across refetches of the same avatar) yet it still changes when the avatar
/// actually changes. Bytes that do not decode as an image (a broken download, a non-image payload)
/// fall back to the raw-byte hash so they still get a deterministic fingerprint.
pub fn avatar_perceptual_hash(bytes: &[u8]) -> String {
    avatar_dhash(bytes).unwrap_or_else(|| avatar_bytes_hash(bytes))
}

/// 64-bit difference hash (dHash): downscale to 9×8 grayscale and set one bit per row position where
/// a pixel is darker than its right neighbor. `None` when the bytes do not decode as an image.
fn avatar_dhash(bytes: &[u8]) -> Option<String> {
    let image = crate::services::transcode::decode_image_within_limits(bytes).ok()?;
    let small = image::imageops::resize(
        &image.to_luma8(),
        9,
        8,
        image::imageops::FilterType::Triangle,
    );
    let mut bits: u64 = 0;
    let mut bit = 0u32;
    for y in 0..8u32 {
        for x in 0..8u32 {
            if small.get_pixel(x, y)[0] < small.get_pixel(x + 1, y)[0] {
                bits |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    Some(format!("dhash:{bits:016x}"))
}

/// Hamming distance between two `dhash:` fingerprints, or `None` if either side is not a parseable
/// dHash (e.g. the raw-byte fallback, which has no meaningful bitwise distance).
fn dhash_hamming(a: &str, b: &str) -> Option<u32> {
    let va = u64::from_str_radix(a.strip_prefix("dhash:")?, 16).ok()?;
    let vb = u64::from_str_radix(b.strip_prefix("dhash:")?, 16).ok()?;
    Some((va ^ vb).count_ones())
}

/// Max dHash Hamming distance still treated as the SAME avatar.
///
/// dHash is a *perceptual* fingerprint, meant to be compared by Hamming distance — not for equality.
/// Avatar CDNs (WeChat's `wx.qlogo.cn`) re-encode the JPEG on every request, and on near-flat image
/// regions the 8×8 dHash flips a bit or two between otherwise-identical re-encodes (observed live:
/// `hamming=1/64`). The previous EXACT-equality check therefore reported a spurious "changed" and
/// re-published the custom emoji on every refresh. A small tolerance absorbs that benign re-encode
/// noise, while a genuine avatar swap (a different image) flips far more bits (≈25–35/64), so the
/// gap is wide. 6/64 leaves ~6× margin over the observed 1-bit noise and stays well below
/// genuine-change territory; raise it if avatars are seen to flap at a higher distance.
const AVATAR_DHASH_MATCH_THRESHOLD: u32 = 6;

/// Whether a freshly computed fingerprint represents the SAME avatar as the stored one.
///
/// Two `dhash:` fingerprints match within [`AVATAR_DHASH_MATCH_THRESHOLD`] Hamming distance. Any
/// other case falls back to exact string equality: no stored hash means there is nothing to match,
/// and a raw-byte fallback hash (decode failed) has no meaningful distance — a dHash↔fallback
/// transition is a real change in how the image is fingerprinted and should re-publish.
fn avatar_fingerprint_matches(stored: Option<&str>, fresh: &str) -> bool {
    match stored {
        None => false,
        Some(stored) => match dhash_hamming(stored, fresh) {
            Some(distance) => distance <= AVATAR_DHASH_MATCH_THRESHOLD,
            None => stored == fresh,
        },
    }
}

/// Tuning for [`AvatarRefreshService`]. Fields are private so every value is funnelled through the
/// validating [`Self::new`] constructor (or [`Default`]) — a struct literal would bypass the `> 0`
/// concurrency check, and a 0 there makes the refresh loop silently check no candidates while still
/// reporting them as "checked". Construct via `new(...)` or `default()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvatarRefreshOptions {
    max_concurrent_downloads: usize,
    request_interval: Duration,
}

impl AvatarRefreshOptions {
    pub fn new(
        max_concurrent_downloads: usize,
        request_interval: Duration,
    ) -> Result<Self, AvatarRefreshOptionsError> {
        if max_concurrent_downloads == 0 {
            return Err(AvatarRefreshOptionsError::ZeroConcurrency);
        }
        Ok(Self {
            max_concurrent_downloads,
            request_interval,
        })
    }
}

impl Default for AvatarRefreshOptions {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: DEFAULT_AVATAR_REFRESH_CONCURRENCY,
            request_interval: DEFAULT_AVATAR_REFRESH_REQUEST_INTERVAL,
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum AvatarRefreshOptionsError {
    #[error("avatar refresh concurrency must be greater than 0")]
    ZeroConcurrency,
}

pub trait AvatarFetcher: Send + Sync {
    fn fetch_avatar<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>>;
}

#[derive(Debug, Clone)]
pub struct HttpAvatarFetcher {
    client: reqwest::Client,
    max_bytes: usize,
    ssrf: SsrfPolicy,
}

impl HttpAvatarFetcher {
    /// Wrap an externally supplied client. SSRF screening defaults to blocking-all; a caller that
    /// injects its own client is responsible for matching the client's resolver policy.
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            max_bytes: DEFAULT_MAX_AVATAR_BYTES,
            ssrf: SsrfPolicy::blocking_all(),
        }
    }

    /// Build a fetcher whose client is hardened against SSRF: a DNS resolver that rejects
    /// disallowed addresses (honouring the policy's allowlist), a bounded redirect policy, and
    /// connect/request timeouts.
    pub fn restricted(policy: SsrfPolicy) -> Self {
        Self {
            client: build_ssrf_guarded_http_client(policy.clone()),
            max_bytes: DEFAULT_MAX_AVATAR_BYTES,
            ssrf: policy,
        }
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

impl Default for HttpAvatarFetcher {
    fn default() -> Self {
        Self::restricted(SsrfPolicy::blocking_all())
    }
}

/// Build a reqwest client hardened against SSRF: a DNS resolver that rejects internal addresses, a
/// bounded redirect policy, connect/request timeouts, and env proxies disabled (a proxy would
/// resolve hostnames itself, bypassing the DNS screen). Shared by the avatar fetcher and the
/// OneBot media downloader (both fetch bridge-sourced CDN urls).
pub(crate) fn build_ssrf_guarded_http_client(policy: SsrfPolicy) -> reqwest::Client {
    let redirect_policy = {
        let policy = policy.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= DEFAULT_AVATAR_MAX_REDIRECTS {
                return attempt.error(AvatarFetchError::new(format!(
                    "url exceeded {DEFAULT_AVATAR_MAX_REDIRECTS} redirects"
                )));
            }
            match attempt.url().scheme() {
                "http" | "https" => {}
                scheme => {
                    let error =
                        AvatarFetchError::new(format!("unsupported redirect scheme: {scheme}"));
                    return attempt.error(error);
                }
            }
            // Literal-IP redirect targets never reach the DNS resolver, so screen them here.
            // Hostname targets pass through and are screened by SsrfGuardResolver at connect time.
            // The `block_private_hosts()` gate preserves the legacy no-host -> rejected behaviour
            // (and the disabled-screening fast path) exactly; the literal screen honours the
            // allowlist via the policy method.
            if policy.block_private_hosts()
                && attempt
                    .url()
                    .host_str()
                    .map(|host| policy.host_literal_is_disallowed(host))
                    .unwrap_or(true)
            {
                let error = AvatarFetchError::new(format!(
                    "redirect target {} is a disallowed address",
                    attempt.url()
                ));
                return attempt.error(error);
            }
            attempt.follow()
        })
    };
    reqwest::Client::builder()
        .connect_timeout(DEFAULT_AVATAR_CONNECT_TIMEOUT)
        .timeout(DEFAULT_AVATAR_REQUEST_TIMEOUT)
        .redirect(redirect_policy)
        .dns_resolver(Arc::new(SsrfGuardResolver { policy }))
        // Env-configured proxies (HTTP_PROXY/HTTPS_PROXY/ALL_PROXY) would tunnel the request
        // through the proxy, which resolves the destination hostname ITSELF — SsrfGuardResolver
        // never runs, silently dropping the private-address screen. Guarded fetches always
        // connect directly.
        .no_proxy()
        .build()
        .expect("avatar HTTP client builder should always succeed")
}

/// A reqwest DNS resolver that rejects hostnames resolving to internal/disallowed addresses.
/// reqwest invokes the resolver for the initial request AND for every redirect hop, so this
/// closes domain-based SSRF and redirect-to-internal bypasses. Literal-IP hosts never reach a
/// resolver, so they are screened separately in `validate_fetch_url` for the entry URL and by
/// the client's redirect policy for literal-IP redirect targets.
struct SsrfGuardResolver {
    policy: SsrfPolicy,
}

impl reqwest::dns::Resolve for SsrfGuardResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })?
                .collect();
            if addrs.is_empty() {
                return Err(format!("avatar host {host} did not resolve to any address").into());
            }
            // `is_ip_allowed` folds in the disabled-screening fast path and the allowlist, so no
            // separate `block_private_hosts` gate is needed here.
            if let Some(blocked) = addrs.iter().find(|addr| !policy.is_ip_allowed(&addr.ip())) {
                return Err(format!(
                    "avatar host {host} resolves to a disallowed address {}",
                    blocked.ip()
                )
                .into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

impl AvatarFetcher for HttpAvatarFetcher {
    fn fetch_avatar<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>> {
        Box::pin(async move {
            guarded_fetch_to_vec(&self.client, url, self.max_bytes, &self.ssrf)
                .await
                .map_err(|error| AvatarFetchError::new(error.message))
        })
    }
}

/// Error from the shared guarded HTTP fetch. Callers map it into their own error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuardedFetchError {
    pub message: String,
    /// Whether the failure looks TRANSIENT (a transport hiccup, a 5xx, or a not-yet-propagated
    /// 404/408/425/429) and is therefore worth retrying — versus PERMANENT (bad/blocked url, an
    /// oversized body, or a 4xx client error), where retrying just re-fails. Lets the OneBot media
    /// fetch retry flaky CDN reads (QQ edges transiently 404 a freshly-sent image; the container's
    /// egress occasionally drops a request) without re-attempting a download that will always fail
    /// or re-downloading an over-cap body.
    pub retryable: bool,
}

impl GuardedFetchError {
    /// A PERMANENT failure (the default): not worth retrying.
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }

    /// A TRANSIENT failure worth retrying.
    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
}

impl std::fmt::Display for GuardedFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GuardedFetchError {}

/// Validate a fetch entry URL before any connection: require an `http`/`https` scheme and — when
/// private hosts are blocked — reject literal-IP hosts in disallowed ranges. Hostnames pass here;
/// they are screened at DNS time by [`SsrfGuardResolver`]. This closes the IP-literal entry hole
/// the DNS resolver cannot ([`hyper`] skips resolution when the host is already an IP literal).
pub(crate) fn validate_fetch_url(url: &str, policy: &SsrfPolicy) -> Result<(), GuardedFetchError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| GuardedFetchError::new(format!("invalid url: {error}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(GuardedFetchError::new(format!(
                "unsupported url scheme: {scheme}"
            )));
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err(GuardedFetchError::new("url has no host"));
    };
    // `host_literal_is_disallowed` returns false when screening is disabled, so no separate
    // `block_private_hosts` gate is needed; the allowlist is honoured inside the policy.
    if policy.host_literal_is_disallowed(host) {
        return Err(GuardedFetchError::new(format!(
            "url host {host} is a disallowed address"
        )));
    }
    Ok(())
}

/// Fetch `url` over the SSRF-guarded `client`, enforcing three layers reused by both the avatar
/// fetcher and the OneBot media downloader (both fetch bridge-sourced CDN urls):
///   1. the entry-URL guard ([`validate_fetch_url`], which also covers IP-literal hosts),
///   2. a `Content-Length` pre-check, and
///   3. a streaming accumulator capped at `max_bytes` (so a chunked/length-lying body cannot OOM).
pub(crate) async fn guarded_fetch_to_vec(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    policy: &SsrfPolicy,
) -> Result<Vec<u8>, GuardedFetchError> {
    validate_fetch_url(url, policy)?;
    // A send failure is transport-level (connection reset/refused, TLS, DNS, timeout) — transient.
    // `without_url()` on every reqwest error below: its Display appends `for url (<full url>)`,
    // and these messages reach WARN-level failure reports (the logging guidelines forbid full
    // URLs there — query strings can carry CDN signatures, WeChat paths are capability tokens).
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| GuardedFetchError::transient(error.without_url().to_string()))?;
    // An HTTP error status: retry 5xx and the "not ready yet" 404/408/425/429 (a QQ CDN edge 404s a
    // freshly-sent image until it propagates); other 4xx are permanent client errors.
    if let Err(error) = response.error_for_status_ref() {
        let retryable = error
            .status()
            .is_none_or(|s| s.is_server_error() || matches!(s.as_u16(), 404 | 408 | 425 | 429));
        let message = error.without_url().to_string();
        return Err(if retryable {
            GuardedFetchError::transient(message)
        } else {
            GuardedFetchError::new(message)
        });
    }

    if response
        .content_length()
        .is_some_and(|len| len > u64::try_from(max_bytes).expect("usize fits into u64"))
    {
        return Err(fetch_too_large_error(max_bytes));
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        // A mid-stream chunk error is transport-level — transient.
        let chunk =
            chunk.map_err(|error| GuardedFetchError::transient(error.without_url().to_string()))?;
        bytes = append_capped_chunk(bytes, &chunk, max_bytes)?;
    }

    Ok(bytes)
}

fn append_capped_chunk(
    mut bytes: Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, GuardedFetchError> {
    if bytes.len().saturating_add(chunk.len()) > max_bytes {
        return Err(fetch_too_large_error(max_bytes));
    }
    bytes.extend_from_slice(chunk);
    Ok(bytes)
}

fn fetch_too_large_error(max_bytes: usize) -> GuardedFetchError {
    GuardedFetchError::new(format!("response is larger than {max_bytes} bytes"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarFetchError {
    pub message: String,
}

impl AvatarFetchError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AvatarFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AvatarFetchError {}

#[derive(Debug, thiserror::Error)]
pub enum AvatarRefreshError {
    #[error("avatar fetch failed: {0:?}")]
    Fetch(AvatarRefreshFailure),

    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AvatarRefreshReport {
    pub checked: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub stale_url: usize,
    pub missing_url: usize,
    pub failures: Vec<AvatarRefreshFailure>,
}

impl AvatarRefreshReport {
    fn record(&mut self, outcome: AvatarRefreshOutcome) {
        match outcome {
            AvatarRefreshOutcome::Changed { .. } => self.changed += 1,
            AvatarRefreshOutcome::Unchanged { .. } => self.unchanged += 1,
            AvatarRefreshOutcome::StaleUrl { .. } => self.stale_url += 1,
            AvatarRefreshOutcome::MissingUrl { .. } => self.missing_url += 1,
        }
    }

    pub fn is_complete_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// A compact, log-friendly join of the failure reasons (empty string when there are none), so
    /// a partial-failure log can show WHY a fetch failed instead of only the count. URLs are
    /// redacted to host + path prefix per the logging guidelines (the full URL stays available on
    /// [`AvatarRefreshFailure::avatar_url`] for callers that need it outside logs).
    pub fn failure_detail(&self) -> String {
        self.failures
            .iter()
            .map(|failure| {
                format!(
                    "peer#{} ({}): {}",
                    failure.remote_peer_id.0,
                    redacted_url_for_log(&failure.avatar_url),
                    failure.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Reduce a URL to its host plus a short path prefix for log lines. The logging guidelines forbid
/// full URLs at WARN/INFO: query strings can carry CDN signatures and WeChat avatar paths are
/// capability tokens, so keep just enough to identify which endpoint was being fetched.
fn redacted_url_for_log(url: &str) -> String {
    const PATH_PREFIX_CHARS: usize = 24;
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return "<unparseable url>".to_string();
    };
    let host = parsed.host_str().unwrap_or("<no host>");
    let path = parsed.path();
    match path.char_indices().nth(PATH_PREFIX_CHARS) {
        Some((cut, _)) => format!("{host}{}…", &path[..cut]),
        None => format!("{host}{path}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarRefreshFailure {
    pub remote_peer_id: RemotePeerId,
    pub avatar_url: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvatarRefreshOutcome {
    Changed {
        remote_peer_id: RemotePeerId,
        avatar_hash: String,
    },
    Unchanged {
        remote_peer_id: RemotePeerId,
        avatar_hash: String,
    },
    StaleUrl {
        remote_peer_id: RemotePeerId,
        avatar_hash: String,
    },
    MissingUrl {
        remote_peer_id: RemotePeerId,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{
        AVATAR_DHASH_MATCH_THRESHOLD, AvatarFetchError, AvatarFetcher, AvatarRefreshFailure,
        AvatarRefreshOptions, AvatarRefreshOptionsError, AvatarRefreshOutcome,
        AvatarRefreshService, HttpAvatarFetcher, SsrfPolicy, append_capped_chunk,
        avatar_bytes_hash, avatar_fingerprint_matches, avatar_perceptual_hash,
        avatar_url_is_version_key, build_ssrf_guarded_http_client, constructed_avatar_url,
        guarded_fetch_to_vec, redacted_url_for_log, url_avatar_fingerprint, validate_fetch_url,
    };
    use crate::domain::{ImType, PeerType, RemotePeerKey};
    use crate::store::SqliteStore;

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

    #[derive(Clone)]
    struct ConcurrencyTrackingFetcher {
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl ConcurrencyTrackingFetcher {
        fn new(delay: Duration) -> Self {
            Self {
                in_flight: Arc::new(AtomicUsize::new(0)),
                max_in_flight: Arc::new(AtomicUsize::new(0)),
                delay,
            }
        }

        fn max_in_flight(&self) -> usize {
            self.max_in_flight.load(Ordering::SeqCst)
        }
    }

    impl AvatarFetcher for ConcurrencyTrackingFetcher {
        fn fetch_avatar<'a>(
            &'a self,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, AvatarFetchError>> + Send + 'a>,
        > {
            Box::pin(async move {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(url.as_bytes().to_vec())
            })
        }
    }

    #[tokio::test]
    async fn refresh_candidates_updates_changed_avatar_hashes() {
        let store = migrated_store().await;
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                Some("old-hash"),
            )
            .await
            .unwrap();
        let fetcher = FakeAvatarFetcher::default()
            .with_response("https://example.com/alice.png", Ok(b"new-avatar".to_vec()));
        let service = AvatarRefreshService::new(store.clone(), fetcher.clone());

        let report = service.refresh_candidates(10, 0).await.unwrap();
        let peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();

        assert_eq!(report.checked, 1);
        assert_eq!(report.changed, 1);
        assert_eq!(report.unchanged, 0);
        assert_eq!(report.failures, Vec::new());
        assert_eq!(
            peer.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"new-avatar").as_str())
        );
        assert_eq!(fetcher.calls(), vec!["https://example.com/alice.png"]);
    }

    #[tokio::test]
    async fn refresh_candidates_keeps_going_when_fetch_fails() {
        let store = migrated_store().await;
        let alice = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let bob = RemotePeerKey::new(ImType::Qq, PeerType::User, "10002");
        let alice_id = store
            .upsert_remote_peer(
                &alice,
                Some("Alice"),
                Some("https://example.com/alice.png"),
                None,
            )
            .await
            .unwrap();
        store
            .upsert_remote_peer(&bob, Some("Bob"), Some("https://example.com/bob.png"), None)
            .await
            .unwrap();
        let fetcher = FakeAvatarFetcher::default()
            .with_response(
                "https://example.com/alice.png",
                Err(AvatarFetchError::new("download failed")),
            )
            .with_response("https://example.com/bob.png", Ok(b"bob-avatar".to_vec()));
        let service = AvatarRefreshService::new(store.clone(), fetcher);

        let report = service.refresh_candidates(10, 0).await.unwrap();
        let bob_peer = store.remote_peer_by_key(&bob).await.unwrap().unwrap();

        assert_eq!(report.checked, 2);
        assert_eq!(report.changed, 1);
        assert_eq!(
            report.failures,
            vec![AvatarRefreshFailure {
                remote_peer_id: alice_id,
                avatar_url: "https://example.com/alice.png".to_owned(),
                message: "download failed".to_owned(),
            }]
        );
        assert_eq!(
            bob_peer.avatar_hash.as_deref(),
            Some(avatar_bytes_hash(b"bob-avatar").as_str())
        );
    }

    #[tokio::test]
    async fn refresh_peer_keeps_hash_but_advances_rotation_cursor_when_unchanged() {
        let store = migrated_store().await;
        // A QQ peer: its URL is identity-addressed, so the refresh downloads + content-hashes. (WeChat
        // is URL-keyed and never downloads — covered by
        // `wechat_avatar_change_detection_keys_on_url_without_downloading`.)
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        let avatar_hash = avatar_bytes_hash(b"same-avatar");
        store
            .upsert_remote_peer(
                &peer_key,
                Some("Room"),
                Some("https://example.com/room.png"),
                Some(&avatar_hash),
            )
            .await
            .unwrap();
        let peer = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();
        let fetcher = FakeAvatarFetcher::default()
            .with_response("https://example.com/room.png", Ok(b"same-avatar".to_vec()));
        let service = AvatarRefreshService::new(store.clone(), fetcher);

        let outcome = service.refresh_peer(peer.clone()).await.unwrap();

        assert_eq!(
            outcome,
            AvatarRefreshOutcome::Unchanged {
                remote_peer_id: peer.id,
                avatar_hash: avatar_hash.clone(),
            }
        );
        let stored = store.remote_peer_by_key(&peer_key).await.unwrap().unwrap();
        assert_eq!(stored.avatar_hash.as_deref(), Some(avatar_hash.as_str()));
        // An unchanged check must still advance the rotation cursor, or a page of
        // unchanged peers would stay stalest forever and starve the rest of the table.
        let checked_at: Option<i64> =
            sqlx::query_scalar("SELECT avatar_checked_at FROM remote_peer WHERE id = ?")
                .bind(peer.id.0)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(checked_at.is_some());
    }

    #[tokio::test]
    async fn failed_fetch_still_advances_the_rotation_cursor() {
        let store = migrated_store().await;
        let alice = RemotePeerKey::new(ImType::Qq, PeerType::User, "10001");
        store
            .upsert_remote_peer(
                &alice,
                Some("Alice"),
                Some("https://example.com/dead.png"),
                None,
            )
            .await
            .unwrap();
        let fetcher = FakeAvatarFetcher::default().with_response(
            "https://example.com/dead.png",
            Err(AvatarFetchError::new("404")),
        );
        let service = AvatarRefreshService::new(store.clone(), fetcher);

        let report = service.refresh_candidates(10, 0).await.unwrap();
        assert_eq!(report.failures.len(), 1);

        // A peer whose avatar URL permanently fails must rotate to the back of the page,
        // not pin itself (and every other dead URL) to the front forever.
        store
            .upsert_remote_peer(
                &RemotePeerKey::new(ImType::Qq, PeerType::User, "10002"),
                Some("Carol"),
                Some("https://example.com/carol.png"),
                None,
            )
            .await
            .unwrap();
        let page = store
            .list_remote_peers_with_avatar_url(10, 0)
            .await
            .unwrap();
        let order: Vec<_> = page.iter().map(|p| p.key.remote_id.as_str()).collect();
        assert_eq!(order, ["10002", "10001"]);
    }

    #[tokio::test]
    async fn refresh_candidates_honors_max_concurrent_downloads() {
        let store = migrated_store().await;
        for user_id in ["10001", "10002", "10003", "10004"] {
            store
                .upsert_remote_peer(
                    &RemotePeerKey::new(ImType::Qq, PeerType::User, user_id),
                    Some(user_id),
                    Some(&format!("https://example.com/{user_id}.png")),
                    None,
                )
                .await
                .unwrap();
        }
        let fetcher = ConcurrencyTrackingFetcher::new(Duration::from_millis(10));
        let options = AvatarRefreshOptions::new(2, Duration::ZERO).unwrap();
        let service = AvatarRefreshService::new(store, fetcher.clone()).with_options(options);

        let report = service.refresh_candidates(10, 0).await.unwrap();

        assert_eq!(report.checked, 4);
        assert_eq!(report.changed, 4);
        assert_eq!(fetcher.max_in_flight(), 2);
    }

    #[test]
    fn avatar_refresh_options_reject_zero_concurrency() {
        assert_eq!(
            AvatarRefreshOptions::new(0, Duration::ZERO).unwrap_err(),
            AvatarRefreshOptionsError::ZeroConcurrency
        );
    }

    #[test]
    fn http_avatar_fetcher_accepts_only_http_urls() {
        let policy = SsrfPolicy::blocking_all();
        assert!(validate_fetch_url("https://example.com/avatar.png", &policy).is_ok());
        assert!(validate_fetch_url("http://example.com/avatar.png", &policy).is_ok());

        assert_eq!(
            validate_fetch_url("file:///tmp/avatar.png", &policy)
                .unwrap_err()
                .message,
            "unsupported url scheme: file"
        );
        assert!(
            validate_fetch_url("not a url", &policy)
                .unwrap_err()
                .message
                .starts_with("invalid url:")
        );
    }

    #[test]
    fn validate_fetch_url_blocks_internal_ip_literals() {
        let policy = SsrfPolicy::blocking_all();
        for url in [
            "http://127.0.0.1/avatar.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/x",
            "http://192.168.1.1/x",
            "http://172.16.0.1/x",
            "http://0.0.0.0/x",
            "http://100.64.0.1/x",
            "http://[::1]/x",
            "http://[fe80::1]/x",
            "http://[fc00::1]/x",
            "http://[::ffff:127.0.0.1]/x",
        ] {
            assert!(
                validate_fetch_url(url, &policy).is_err(),
                "expected {url} to be rejected"
            );
        }
    }

    #[test]
    fn validate_fetch_url_allows_public_hosts() {
        let policy = SsrfPolicy::blocking_all();
        assert!(validate_fetch_url("https://q.qlogo.cn/g?b=qq&nk=1&s=640", &policy).is_ok());
        assert!(validate_fetch_url("https://example.com/avatar.png", &policy).is_ok());
    }

    #[test]
    fn validate_fetch_url_allows_internal_when_blocking_disabled() {
        let policy = SsrfPolicy::disabled();
        assert!(validate_fetch_url("http://127.0.0.1/avatar.png", &policy).is_ok());
        assert!(validate_fetch_url("http://192.168.1.1/x", &policy).is_ok());
        // scheme is still enforced even when private hosts are allowed
        assert!(validate_fetch_url("file:///etc/passwd", &policy).is_err());
    }

    #[test]
    fn validate_fetch_url_honours_cidr_allowlist() {
        // An allowlisted otherwise-disallowed IP-literal entry url passes; a non-allowlisted one
        // still fails; other disallowed ranges remain blocked. (Mirrors the fake-ip use case.)
        let allow: Vec<ipnet::IpNet> = vec!["198.18.0.0/15".parse().unwrap()];
        let policy = SsrfPolicy::new(true, Arc::from(allow));
        assert!(validate_fetch_url("http://198.18.13.46/img", &policy).is_ok());
        assert!(validate_fetch_url("http://[::ffff:198.18.13.46]/img", &policy).is_ok());
        assert!(validate_fetch_url("http://169.254.169.254/x", &policy).is_err());
        assert!(validate_fetch_url("http://127.0.0.1/x", &policy).is_err());
    }

    #[test]
    fn avatar_perceptual_hash_is_stable_across_reencoding_and_detects_changes() {
        use image::{DynamicImage, ImageBuffer, Luma};

        // Horizontal grayscale gradient — its 8×8 dHash is fully determined by the left→right
        // brightness order, so it survives lossy re-compression unchanged.
        fn gradient(reversed: bool) -> DynamicImage {
            let img = ImageBuffer::from_fn(64, 64, |x, _y| {
                let v = (x * 4) as u8;
                Luma([if reversed { 255 - v } else { v }])
            });
            DynamicImage::ImageLuma8(img)
        }
        fn jpeg(img: &DynamicImage, quality: u8) -> Vec<u8> {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality)
                .encode_image(img)
                .unwrap();
            buf.into_inner()
        }

        let a_high = jpeg(&gradient(false), 90);
        let a_low = jpeg(&gradient(false), 72);
        let b_high = jpeg(&gradient(true), 90);

        // Same image, two different JPEG encodings (as WeChat's CDN re-compresses each fetch) → the
        // bytes differ but the perceptual hash is identical: no spurious "avatar changed".
        assert_ne!(
            a_high, a_low,
            "the two encodings must differ at the byte level"
        );
        assert_eq!(
            avatar_perceptual_hash(&a_high),
            avatar_perceptual_hash(&a_low)
        );
        // A genuinely different avatar yields a different hash.
        assert_ne!(
            avatar_perceptual_hash(&a_high),
            avatar_perceptual_hash(&b_high)
        );
        // Undecodable bytes fall back to the raw-byte hash.
        assert_eq!(
            avatar_perceptual_hash(b"not an image"),
            avatar_bytes_hash(b"not an image")
        );
    }

    #[test]
    fn avatar_fingerprint_matches_absorbs_reencode_noise_but_detects_real_changes() {
        // Real observed live flap: a WeChat re-encode of the SAME avatar flipped exactly one dHash
        // bit (`...171b...` -> `...161b...`). It must count as UNCHANGED so the custom emoji is not
        // re-published every refresh — the bug this fix closes.
        assert!(avatar_fingerprint_matches(
            Some("dhash:08171b3b2b2b0704"),
            "dhash:08161b3b2b2b0704"
        ));

        // Exactly at the threshold still matches; one bit over is a change.
        let base: u64 = 0x0817_1b3b_2b2b_0704;
        let at = base ^ ((1u64 << AVATAR_DHASH_MATCH_THRESHOLD) - 1);
        let over = base ^ ((1u64 << (AVATAR_DHASH_MATCH_THRESHOLD + 1)) - 1);
        assert_eq!((base ^ at).count_ones(), AVATAR_DHASH_MATCH_THRESHOLD);
        assert_eq!((base ^ over).count_ones(), AVATAR_DHASH_MATCH_THRESHOLD + 1);
        assert!(avatar_fingerprint_matches(
            Some(&format!("dhash:{base:016x}")),
            &format!("dhash:{at:016x}")
        ));
        assert!(!avatar_fingerprint_matches(
            Some(&format!("dhash:{base:016x}")),
            &format!("dhash:{over:016x}")
        ));

        // A genuinely different avatar (many bits flipped) is a change.
        assert!(!avatar_fingerprint_matches(
            Some("dhash:0000000000000000"),
            "dhash:ffffffffffffffff"
        ));

        // No stored fingerprint -> first assignment, which is a change.
        assert!(!avatar_fingerprint_matches(None, "dhash:08171b3b2b2b0704"));

        // Raw-byte fallback (decode failed) has no bitwise distance -> exact equality only.
        assert!(avatar_fingerprint_matches(
            Some("fnv1a64:d55785be202ecd4b"),
            "fnv1a64:d55785be202ecd4b"
        ));
        assert!(!avatar_fingerprint_matches(
            Some("fnv1a64:d55785be202ecd4b"),
            "fnv1a64:d55786be202ecefe"
        ));
        // A dHash -> fallback transition (decode started failing) counts as a change.
        assert!(!avatar_fingerprint_matches(
            Some("dhash:08171b3b2b2b0704"),
            "fnv1a64:d55785be202ecd4b"
        ));
    }

    #[test]
    fn constructed_avatar_url_builds_qq_urls_and_skips_wechat() {
        assert_eq!(
            constructed_avatar_url(ImType::Qq, PeerType::User, "10001").as_deref(),
            Some("https://q.qlogo.cn/headimg_dl?dst_uin=10001&spec=140")
        );
        assert_eq!(
            constructed_avatar_url(ImType::Qq, PeerType::Group, "42").as_deref(),
            Some("https://p.qlogo.cn/gh/42/42/0")
        );
        // WeChat avatars are content-addressed URLs the OneBot provides; nothing to construct.
        assert_eq!(
            constructed_avatar_url(ImType::WeChat, PeerType::User, "wxid_x"),
            None
        );
        assert_eq!(
            constructed_avatar_url(ImType::WeChat, PeerType::Group, "x@chatroom"),
            None
        );
    }

    #[test]
    fn avatar_url_version_key_helpers() {
        assert!(avatar_url_is_version_key(ImType::WeChat));
        assert!(!avatar_url_is_version_key(ImType::Qq));
        // The fingerprint keys on the PATH only — scheme, host/mirror, and query are stripped — so the
        // OneBot's drifting URL forms for one unchanged avatar all collapse to a single key.
        assert_eq!(
            url_avatar_fingerprint("https://wx.qlogo.cn/mmhead/ver_1/TOKEN/0"),
            "url:/mmhead/ver_1/TOKEN/0"
        );
        // http vs https, a rotated CDN mirror, and a trailing query all yield the SAME fingerprint.
        for variant in [
            "http://wx.qlogo.cn/mmhead/ver_1/TOKEN/0",
            "https://thirdwx.qlogo.cn/mmhead/ver_1/TOKEN/0",
            "https://wx2.qlogo.cn/mmhead/ver_1/TOKEN/0?t=123",
        ] {
            assert_eq!(
                url_avatar_fingerprint(variant),
                "url:/mmhead/ver_1/TOKEN/0",
                "variant {variant} should normalize to the same key"
            );
        }
        // A genuinely different avatar (different token) is still a different key.
        assert_ne!(
            url_avatar_fingerprint("https://wx.qlogo.cn/mmhead/ver_1/OTHER/0"),
            url_avatar_fingerprint("https://wx.qlogo.cn/mmhead/ver_1/TOKEN/0"),
        );
        // A string that is not a URL is keyed verbatim (nothing to normalize).
        assert_eq!(url_avatar_fingerprint("not-a-url"), "url:not-a-url");
    }

    #[test]
    fn redacted_url_drops_query_and_truncates_long_paths() {
        // Query strings (potential CDN signatures) never survive.
        assert_eq!(
            redacted_url_for_log("https://q.qlogo.cn/headimg_dl?dst_uin=12345&spec=140"),
            "q.qlogo.cn/headimg_dl"
        );
        // Long paths (WeChat capability tokens) are cut to a prefix.
        let redacted =
            redacted_url_for_log("https://wx.qlogo.cn/mmhead/ver_1/AbCdEfGhIjKlMnOpQrStUvWxYz/0");
        assert_eq!(redacted, "wx.qlogo.cn/mmhead/ver_1/AbCdEfGhIj…");
        // Junk input degrades to a placeholder instead of echoing the input back.
        assert_eq!(redacted_url_for_log("not a url"), "<unparseable url>");
    }

    #[test]
    fn failure_detail_redacts_urls() {
        let mut report = super::AvatarRefreshReport::default();
        report.failures.push(AvatarRefreshFailure {
            remote_peer_id: crate::domain::RemotePeerId(7),
            avatar_url: "https://p.qlogo.cn/gh/123/123/0?sig=SECRET".to_string(),
            message: "fetch failed".to_string(),
        });
        let detail = report.failure_detail();
        assert!(detail.contains("peer#7"), "detail: {detail}");
        assert!(
            detail.contains("p.qlogo.cn/gh/123/123/0"),
            "detail: {detail}"
        );
        assert!(
            !detail.contains("SECRET"),
            "query must be redacted: {detail}"
        );
    }

    #[tokio::test]
    async fn wechat_avatar_change_detection_keys_on_url_without_downloading() {
        let store = migrated_store().await;
        let wx = RemotePeerKey::new(ImType::WeChat, PeerType::User, "wxid_a");
        let url = "https://wx.qlogo.cn/mmhead/ver_1/TOKEN_A/0";
        store
            .upsert_remote_peer(&wx, Some("Wx"), Some(url), None)
            .await
            .unwrap();
        // No fake responses are registered: were the WeChat path to download, the fetch would be
        // recorded in `calls()`. It must stay empty — WeChat change-detection is URL-keyed.
        let fetcher = FakeAvatarFetcher::default();
        let service = AvatarRefreshService::new(store.clone(), fetcher.clone());

        let report = service.refresh_candidates(10, 0).await.unwrap();
        assert_eq!(report.changed, 1);
        assert_eq!(report.failures, Vec::new());
        assert!(
            fetcher.calls().is_empty(),
            "WeChat avatars are URL-keyed; the refresh must not download"
        );
        assert_eq!(
            store
                .remote_peer_by_key(&wx)
                .await
                .unwrap()
                .unwrap()
                .avatar_hash
                .as_deref(),
            Some("url:/mmhead/ver_1/TOKEN_A/0")
        );

        // Same URL on the next pass -> unchanged, and still no download.
        let report = service.refresh_candidates(10, 0).await.unwrap();
        assert_eq!(report.unchanged, 1);
        assert_eq!(report.changed, 0);
        assert!(fetcher.calls().is_empty());
    }

    #[tokio::test]
    async fn wechat_avatar_url_scheme_or_mirror_drift_does_not_report_changed() {
        // Regression: the OneBot returns the SAME unchanged WeChat avatar under drifting URL strings
        // (http<->https, rotated CDN mirror). The old raw-URL fingerprint re-reported "changed" every
        // cycle forever (never converged). Keying on the path collapses the variants -> Unchanged.
        let store = migrated_store().await;
        let wx = RemotePeerKey::new(ImType::WeChat, PeerType::User, "wxid_a");
        // Seed as if a prior refresh stored the https form, then the roster rewrote avatar_url to the
        // http form of the very same avatar (same path token) — exactly the live drift.
        store
            .upsert_remote_peer(
                &wx,
                Some("Wx"),
                Some("http://wx2.qlogo.cn/mmhead/ver_1/TOKEN_A/0"),
                Some("url:/mmhead/ver_1/TOKEN_A/0"),
            )
            .await
            .unwrap();
        let fetcher = FakeAvatarFetcher::default();
        let service = AvatarRefreshService::new(store.clone(), fetcher.clone());

        let report = service.refresh_candidates(10, 0).await.unwrap();
        assert_eq!(
            report.unchanged, 1,
            "scheme/mirror drift must not count as changed"
        );
        assert_eq!(report.changed, 0);
        assert!(fetcher.calls().is_empty());
    }

    #[test]
    fn append_capped_chunk_enforces_max_bytes() {
        let bytes = append_capped_chunk(Vec::new(), b"abc", 5).unwrap();
        let bytes = append_capped_chunk(bytes, b"de", 5).unwrap();

        assert_eq!(bytes, b"abcde");
        assert_eq!(
            append_capped_chunk(bytes, b"f", 5).unwrap_err().message,
            "response is larger than 5 bytes"
        );
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    async fn stub_http_server(listener: tokio::net::TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let port = listener.local_addr().unwrap().port();
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut buf = vec![0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let response = if path.contains("redir") {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/avatar.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else if path.contains("biglen") {
                // Honest-looking but oversized Content-Length: the pre-check must reject it before
                // reading the (here deliberately short) body.
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\nshort".to_owned()
            } else if path.contains("bigbody") {
                // No Content-Length — a body that lies about / hides its size. The streaming
                // accumulator must cap it instead of buffering without bound.
                let body = "x".repeat(4096);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n{body}"
                )
            } else if path.contains("status404") {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else if path.contains("status500") {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else if path.contains("status400") {
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 12\r\nConnection: close\r\n\r\navatar-bytes".to_owned()
            };
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    }

    #[tokio::test]
    async fn restricted_client_fetches_through_resolver_when_private_allowed() {
        // Exercises SsrfGuardResolver for the `localhost` hostname AND proves the resolver
        // returning port 0 does not break the connection (reqwest applies the URL port).
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let fetcher = HttpAvatarFetcher::restricted(SsrfPolicy::disabled());
        let bytes = fetcher
            .fetch_avatar(&format!("http://localhost:{}/avatar.png", addr.port()))
            .await
            .expect("fetch via localhost hostname should succeed");
        assert_eq!(bytes, b"avatar-bytes");
        server.abort();
    }

    #[tokio::test]
    async fn restricted_client_blocks_loopback_hostname() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let fetcher = HttpAvatarFetcher::restricted(SsrfPolicy::blocking_all());
        let result = fetcher
            .fetch_avatar(&format!("http://localhost:{}/avatar.png", addr.port()))
            .await;
        assert!(
            result.is_err(),
            "loopback hostname must be blocked when private hosts are denied"
        );
        server.abort();
    }

    #[tokio::test]
    async fn restricted_client_follows_allowed_redirect() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let fetcher = HttpAvatarFetcher::restricted(SsrfPolicy::disabled());
        let bytes = fetcher
            .fetch_avatar(&format!("http://localhost:{}/redir", addr.port()))
            .await
            .expect("allowed redirect should be followed");
        assert_eq!(bytes, b"avatar-bytes");
        server.abort();
    }

    #[test]
    fn guarded_client_carries_no_proxy_matcher() {
        // WHITE-BOX SENTINEL on reqwest's Debug format: `Client`'s Debug output prints a `proxies`
        // field only when the proxy-matcher list is non-empty, and without `.no_proxy()` the
        // system/env matcher is ALWAYS present (even with no proxy env set), so this probe is
        // deterministic without mutating process env. A reqwest upgrade may change the Debug
        // format and fail this test spuriously — if it does, manually re-verify that
        // `build_ssrf_guarded_http_client` still calls `.no_proxy()` before adapting the probe.
        let client = build_ssrf_guarded_http_client(SsrfPolicy::blocking_all());
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("proxies"),
            "guarded client must not carry a proxy matcher (env proxies bypass the DNS screen): {debug}"
        );
    }

    // --- Shared guarded fetch (used by both the avatar fetcher and the OneBot media path) ---

    #[tokio::test]
    async fn guarded_fetch_rejects_private_ip_literal_entry_url() {
        // An IP-literal entry url never reaches the DNS resolver (hyper skips resolution for
        // literals), so the entry guard — not the resolver — is what must reject it. No server is
        // bound: rejection happens before any connection attempt.
        let client = build_ssrf_guarded_http_client(SsrfPolicy::blocking_all());
        let result = guarded_fetch_to_vec(
            &client,
            "http://127.0.0.1:9/x",
            1 << 20,
            &SsrfPolicy::blocking_all(),
        )
        .await;
        assert!(
            result.is_err(),
            "loopback IP literal must be rejected at the entry guard"
        );
    }

    #[tokio::test]
    async fn guarded_fetch_rejects_oversized_content_length() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let client = build_ssrf_guarded_http_client(SsrfPolicy::disabled());
        let result = guarded_fetch_to_vec(
            &client,
            &format!("http://localhost:{}/biglen", addr.port()),
            1024,
            &SsrfPolicy::disabled(),
        )
        .await;
        assert!(
            matches!(&result, Err(error) if error.message.contains("larger than") && !error.retryable),
            "an oversized Content-Length must be rejected by the pre-check and NOT retried, got {result:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn guarded_fetch_classifies_http_status_retryability() {
        // The OneBot media path retries TRANSIENT failures only. 404 (a QQ CDN edge that has not
        // propagated a freshly-sent image yet) and 5xx are transient; a 4xx client error is permanent.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let client = build_ssrf_guarded_http_client(SsrfPolicy::disabled());
        for (path, want_retryable) in [
            ("status404", true),
            ("status500", true),
            ("status400", false),
        ] {
            let url = format!("http://localhost:{}/{path}", addr.port());
            let result =
                guarded_fetch_to_vec(&client, &url, 1 << 20, &SsrfPolicy::disabled()).await;
            match result {
                Err(error) => assert_eq!(
                    error.retryable, want_retryable,
                    "{path}: retryable mismatch ({})",
                    error.message
                ),
                Ok(_) => panic!("{path}: expected an HTTP-status error"),
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn guarded_fetch_marks_transport_failure_retryable() {
        // Nothing listens on port 1, so the request fails at the transport layer (connection
        // refused) — exactly the "container egress dropped a request" case, which must be retryable.
        let client = build_ssrf_guarded_http_client(SsrfPolicy::disabled());
        let result = guarded_fetch_to_vec(
            &client,
            "http://127.0.0.1:1/x",
            1 << 20,
            &SsrfPolicy::disabled(),
        )
        .await;
        assert!(
            matches!(&result, Err(error) if error.retryable),
            "a transport-level send failure must be retryable, got {result:?}"
        );
    }

    #[tokio::test]
    async fn guarded_fetch_caps_streaming_body_without_content_length() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let client = build_ssrf_guarded_http_client(SsrfPolicy::disabled());
        let result = guarded_fetch_to_vec(
            &client,
            &format!("http://localhost:{}/bigbody", addr.port()),
            1024,
            &SsrfPolicy::disabled(),
        )
        .await;
        assert!(
            matches!(&result, Err(error) if error.message.contains("larger than")),
            "a length-hiding body must be capped by the streaming accumulator, got {result:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn guarded_fetch_returns_body_within_cap() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(stub_http_server(listener));
        let client = build_ssrf_guarded_http_client(SsrfPolicy::disabled());
        let bytes = guarded_fetch_to_vec(
            &client,
            &format!("http://localhost:{}/avatar.png", addr.port()),
            1 << 20,
            &SsrfPolicy::disabled(),
        )
        .await
        .expect("a small body within the cap should succeed");
        assert_eq!(bytes, b"avatar-bytes");
        server.abort();
    }
}
