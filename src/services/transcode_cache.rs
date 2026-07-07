//! Content-addressed cache for sticker/emoji transcodes, shared by BOTH bridge directions.
//!
//! The same 表情 recurs heavily across chats and senders, and each transcode is expensive (rlottie
//! render loop, ffmpeg subprocess, multi-pass lossless re-encode). This cache keys the OUTPUT on a
//! hash of everything that determines it — the transform kind, its version, its runtime params, and
//! the raw input bytes — so identical content is transcoded once and reused thereafter, surviving
//! restarts/redeploys because the only state is the files on disk.
//!
//! Design:
//! - **Key** = `fnv1a128(kind ‖ version ‖ params ‖ input)`. The per-kind `version` lets an algorithm
//!   change invalidate stale entries for free (the key changes; old files orphan and age out). FNV is
//!   fast and dependency-free but is NOT collision-resistant: a crafted-input adversary can forge a
//!   colliding key, and a read serves the colliding file with no input cross-check. The bounded
//!   consequence is cosmetic — one sticker/GIF renders as a different (well-formed, re-encoded) image;
//!   there is no path traversal (the digest is hex), RCE, or data leak. The 128-bit width keeps
//!   accidental collisions astronomically unlikely; we deliberately do NOT pull in a crypto hash to
//!   defend a cosmetic-only spoof. See `super::hash::fnv1a128_update`.
//! - **Path** = `<root>/<first 2 hex>/<kind>.<digest>.<ext>` — hex + a known extension is inherently
//!   filename-safe (no escaping), the extension preserves the format, and the 256-way shard keeps any
//!   one directory small. The sweep only ever deletes files matching exactly this grammar, so a
//!   misconfigured `dir` can never make it unlink unrelated files (see `sweep_blocking`).
//! - **Atomic write** (temp in the same shard dir, fsync before rename) so a crash, a concurrent
//!   writer, OR a power loss can never leave a half-written file that later reads back as a corrupt
//!   "hit". Without the fsync, a power loss can commit the rename to the journal before the temp
//!   file's data blocks land (ext4 delayed allocation; the auto_da_alloc heuristic covers only
//!   renames over an EXISTING file, and cache entries are brand-new paths), leaving an
//!   empty/truncated file that content addressing then serves deterministically forever. The shard
//!   directory is deliberately NOT fsynced — losing the rename itself just means a miss and a
//!   re-transcode. As a second line of defense (and to self-heal entries poisoned before this
//!   fsync existed), a zero-byte file is treated as a miss and repaired in place.
//! - **Single-flight** per key so a burst of the same brand-new sticker (group spam, cold cache after
//!   redeploy) transcodes once, not N times. Correctness does NOT depend on it — the atomic write +
//!   double-checked read cover races; it only avoids wasted CPU.
//! - **Eviction is an in-process periodic sweep** ([`run_sweep_loop`]) that trims the directory to a
//!   byte budget, deleting oldest-mtime first — mirroring the `message_mapping` retention job, so it
//!   ships in the binary (no host cron) and is drained on shutdown. Each pass walks the directory;
//!   there is no in-memory index. (mtime is not touched on a hit, so this is FIFO: a hot-but-old
//!   entry that gets evicted is simply re-transcoded once.)
//! - Voice (ogg/wav) is deliberately NOT cached — voice clips essentially never recur.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use tokio::io::AsyncWriteExt;

use super::hash::{FNV1A128_OFFSET_BASIS, fnv1a128_update};

/// Delay before the first eviction sweep, so startup work isn't competing with a directory walk.
const SWEEP_STARTUP_DELAY: Duration = Duration::from_secs(60);

/// Grace before an orphaned `.tmp.*` write (left by a crash between write and rename) is reaped by the
/// sweep. A live write completes in well under a second, so anything older is provably dead.
const TMP_REAP_GRACE: Duration = Duration::from_secs(60 * 60);

/// The transcodes that produce cacheable sticker output. Each maps to one transform and one output
/// format. (Voice transcodes are intentionally absent — they don't recur.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeKind {
    /// remote→TG: any sticker image → lossless WebP (shrink-to-fit).
    StickerWebp,
    /// remote→TG: animated GIF sticker → WEBM/VP9.
    GifToWebm,
    /// TG→remote: `.tgs` Lottie → GIF (rlottie).
    TgsToGif,
    /// TG→remote: WEBM/VP9 video sticker → GIF.
    WebmToGif,
    /// TG→remote: static webp/png sticker → single-frame transparent GIF.
    StaticToGif,
}

impl TranscodeKind {
    /// Every variant — lets the eviction sweep recognise the cache's own filename grammar so it never
    /// deletes a file it did not write.
    const ALL: [TranscodeKind; 5] = [
        Self::StickerWebp,
        Self::GifToWebm,
        Self::TgsToGif,
        Self::WebmToGif,
        Self::StaticToGif,
    ];

    /// Stable filename-safe tag (`[a-z_]`), also the human-readable filename prefix.
    const fn tag(self) -> &'static str {
        match self {
            Self::StickerWebp => "sticker_webp",
            Self::GifToWebm => "gif_webm",
            Self::TgsToGif => "tgs_gif",
            Self::WebmToGif => "webm_gif",
            Self::StaticToGif => "static_gif",
        }
    }

    /// Output file extension (preserves the format for debuggability / correct sniffing).
    const fn ext(self) -> &'static str {
        match self {
            Self::StickerWebp => "webp",
            Self::GifToWebm => "webm",
            Self::TgsToGif | Self::WebmToGif | Self::StaticToGif => "gif",
        }
    }

    /// BUMP when this transform's output for the same input changes (algorithm/encoder/constant
    /// change), so stale cache entries are bypassed. Old files orphan and are reclaimed by the
    /// in-process eviction sweep — no manual cache wipe needed.
    const fn version(self) -> u32 {
        match self {
            Self::StickerWebp => 1,
            Self::GifToWebm => 1,
            Self::TgsToGif => 1,
            Self::WebmToGif => 1,
            Self::StaticToGif => 1,
        }
    }
}

/// A content-addressed transcode cache rooted at a directory. Cheap to clone-share via `Arc`.
pub struct TranscodeCache {
    root: PathBuf,
    /// Outputs larger than this are returned but NOT written (one giant GIF shouldn't dominate the
    /// cache budget; it's also unlikely to recur).
    single_entry_max_bytes: usize,
    /// Per-key gates for single-flight. Entries are removed once the last holder finishes.
    in_flight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Monotonic counter for unique temp-file names during atomic writes.
    tmp_seq: AtomicU64,
}

impl TranscodeCache {
    pub fn new(root: impl Into<PathBuf>, single_entry_max_bytes: usize) -> Self {
        Self {
            root: root.into(),
            single_entry_max_bytes,
            in_flight: Mutex::new(HashMap::new()),
            tmp_seq: AtomicU64::new(0),
        }
    }

    /// Return the cached output for `(kind, params, input)`, or run `produce` (once, under a per-key
    /// single-flight gate), cache its bytes, and return them. Cache I/O failures are swallowed
    /// (best-effort) — they degrade to a plain transcode, never an error. A `produce` error is
    /// returned as-is and NOT cached.
    pub async fn get_or_transcode<E, F, Fut>(
        &self,
        input: &[u8],
        kind: TranscodeKind,
        params: &str,
        produce: F,
    ) -> Result<Vec<u8>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, E>>,
    {
        let (key, path) = self.locate(kind, params, input);

        // Fast path: a hit needs no lock.
        if let Some(bytes) = read_cached(&path).await {
            return Ok(bytes);
        }

        // Single-flight: only one task produces a given key at a time; the rest wait, then re-read.
        // `GateRelease` removes the in-flight map entry on drop, so even a panicking `produce` (rlottie
        // / ffmpeg can panic on hostile input) unwinds without leaking the gate.
        let release = GateRelease {
            cache: self,
            key: &key,
            gate: self.acquire_gate(&key),
        };
        let _guard = release.gate.lock().await;
        if let Some(bytes) = read_cached(&path).await {
            return Ok(bytes);
        }

        let produced = produce().await;
        if let Ok(ref bytes) = produced
            && bytes.len() <= self.single_entry_max_bytes
            && let Err(error) = self.write_atomic(&path, bytes).await
        {
            log::debug!("transcode cache write failed for {key}: {error}");
        }
        produced
    }

    /// The in-flight gate key and on-disk path for a cache entry.
    fn locate(&self, kind: TranscodeKind, params: &str, input: &[u8]) -> (String, PathBuf) {
        let mut digest = fnv1a128_update(FNV1A128_OFFSET_BASIS, kind.tag().as_bytes());
        digest = fnv1a128_update(digest, &kind.version().to_le_bytes());
        digest = fnv1a128_update(digest, params.as_bytes());
        digest = fnv1a128_update(digest, input);
        let hex = format!("{digest:032x}");
        let shard = &hex[0..2];
        let filename = format!("{}.{}.{}", kind.tag(), hex, kind.ext());
        let path = self.root.join(shard).join(&filename);
        (format!("{shard}/{filename}"), path)
    }

    async fn write_atomic(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let dir = path
            .parent()
            .expect("cache path always has a shard-dir parent");
        tokio::fs::create_dir_all(dir).await?;
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        // Temp file in the SAME directory so the rename is atomic (same filesystem).
        let tmp = dir.join(format!(".tmp.{}.{seq}", std::process::id()));
        // fsync the data BEFORE the rename so a power loss can never surface an empty/truncated
        // file at the final path (see the module doc); losing the un-fsynced rename itself is
        // just a miss, so the directory is deliberately not synced. On failure the temp file is
        // removed best-effort — a leftover would otherwise linger until the sweep reaps it.
        if let Err(error) = write_and_sync(&tmp, bytes).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(error);
        }
        if let Err(error) = tokio::fs::rename(&tmp, path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(error);
        }
        Ok(())
    }

    fn acquire_gate(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.in_flight.lock().expect("in_flight mutex poisoned");
        map.entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn release_gate(&self, key: &str, gate: &Arc<tokio::sync::Mutex<()>>) {
        let mut map = self.in_flight.lock().expect("in_flight mutex poisoned");
        // Drop the entry only when no other task still references this gate (map + our `gate` = 2). A
        // waiter that clones between this check and the next insert just rebuilds a gate — benign,
        // since correctness rests on the atomic write + double-checked read, not on single-flight.
        if Arc::strong_count(gate) <= 2 {
            map.remove(key);
        }
    }

    /// Trim the cache directory to `max_bytes` total, deleting least-recently-modified files first; a
    /// no-op when already under budget. Runs the directory walk on the blocking pool. Best-effort:
    /// I/O errors are logged, never propagated.
    pub async fn sweep(&self, max_bytes: u64) {
        let root = self.root.clone();
        match tokio::task::spawn_blocking(move || sweep_blocking(&root, max_bytes)).await {
            Ok(Ok(report)) if report.deleted > 0 => log::info!(
                "transcode cache sweep: removed {} files ({} bytes) to fit the {max_bytes}-byte budget",
                report.deleted,
                report.freed
            ),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => log::debug!("transcode cache sweep failed: {error}"),
            Err(_) => log::debug!("transcode cache sweep task panicked"),
        }
    }
}

/// RAII release of a single-flight gate: dropping it removes the in-flight map entry (when this was
/// the last holder), so the cleanup runs on every exit path — normal return, `?`, or a `produce`
/// panic unwinding through `get_or_transcode`.
struct GateRelease<'a> {
    cache: &'a TranscodeCache,
    key: &'a str,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for GateRelease<'_> {
    fn drop(&mut self) {
        self.cache.release_gate(self.key, &self.gate);
    }
}

/// Write `bytes` and flush them to disk before returning, so the caller's rename can never be
/// journalled ahead of the data.
async fn write_and_sync(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = tokio::fs::File::create(path).await?;
    file.write_all(bytes).await?;
    file.sync_all().await
}

async fn read_cached(path: &Path) -> Option<Vec<u8>> {
    // A zero-byte file can only be power-loss debris (every transcode output format starts with a
    // header, so a legitimate entry is never empty): treat it as a miss, so the re-transcode's
    // atomic write repairs the entry in place.
    tokio::fs::read(path)
        .await
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

#[derive(Default)]
struct SweepReport {
    deleted: usize,
    freed: u64,
}

/// Walk `root/<shard>/<file>`; if the total exceeds `max_bytes`, delete oldest-mtime files until back
/// under it. Two structural safeties: only files matching the cache's own grammar (a 2-hex shard dir
/// holding `<tag>.<32hex>.<ext>`) are ever counted or deleted, so a misconfigured `dir` cannot make
/// the sweep unlink unrelated files; and orphaned `.tmp.*` writes older than [`TMP_REAP_GRACE`] are
/// reaped (they otherwise never count toward the budget nor get cleaned). Per-shard/per-entry I/O
/// errors are skipped best-effort so one bad shard can't void the whole pass. Synchronous — run on the
/// blocking pool.
fn sweep_blocking(root: &Path, max_bytes: u64) -> std::io::Result<SweepReport> {
    if !root.exists() {
        return Ok(SweepReport::default());
    }
    let now = SystemTime::now();
    let mut report = SweepReport::default();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    for shard in std::fs::read_dir(root)? {
        let Ok(shard) = shard else { continue };
        if !shard.file_type().is_ok_and(|ft| ft.is_dir())
            || !is_shard_dir_name(&shard.file_name().to_string_lossy())
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".tmp.") {
                if let Ok(meta) = entry.metadata()
                    && let Ok(modified) = meta.modified()
                    && now
                        .duration_since(modified)
                        .is_ok_and(|age| age > TMP_REAP_GRACE)
                {
                    let _ = std::fs::remove_file(entry.path());
                }
                continue;
            }
            if !is_cache_file_name(&name) {
                continue;
            }
            // `DirEntry::metadata` does not follow symlinks, so a planted symlink (file_type != file)
            // is skipped — the sweep never reads through nor unlinks a link's target.
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            total += size;
            files.push((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                size,
                entry.path(),
            ));
        }
    }
    if total <= max_bytes {
        return Ok(report);
    }
    files.sort_by_key(|(mtime, _, _)| *mtime); // oldest first
    for (_, size, path) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= size;
            report.freed += size;
            report.deleted += 1;
        }
    }
    Ok(report)
}

/// A cache shard directory name: exactly two lowercase-hex chars (the first 2 of the 128-bit digest).
fn is_shard_dir_name(name: &str) -> bool {
    name.len() == 2 && is_lower_hex(name.as_bytes())
}

/// A cache output file name: `<kind tag>.<hex digest>.<ext>`, with `tag` and `ext` belonging to the
/// same [`TranscodeKind`]. Accepts both the current 32-hex (FNV-128) digest and the legacy 16-hex
/// (FNV-64) one written before the key widened — those entries are no longer cache hits, so they must
/// still be counted and evicted instead of orphaning outside the byte budget. Matching this grammar is
/// what bounds the sweep to files the cache itself wrote (tags contain no `.`, so a 3-way split is
/// unambiguous).
fn is_cache_file_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let (Some(tag), Some(digest), Some(ext), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    matches!(digest.len(), 16 | 32)
        && is_lower_hex(digest.as_bytes())
        && TranscodeKind::ALL
            .iter()
            .any(|kind| kind.tag() == tag && kind.ext() == ext)
}

fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Background eviction loop: an initial delay, then `sweep` + `sleep(interval)` forever. Spawn on the
/// runtime's `BackgroundTasks` so shutdown abandons it at the next await point — a skipped sweep is
/// harmless, the next pass re-covers it. This is the in-binary alternative to a host cron.
pub async fn run_sweep_loop(cache: Arc<TranscodeCache>, max_bytes: u64, interval: Duration) {
    tokio::time::sleep(SWEEP_STARTUP_DELAY).await;
    loop {
        cache.sweep(max_bytes).await;
        tokio::time::sleep(interval).await;
    }
}

/// Process-global cache, installed once at startup. Absent (e.g. in tests or when disabled) means
/// [`cached`] degrades to a plain transcode — the cache is a transparent accelerator.
static GLOBAL: OnceLock<Arc<TranscodeCache>> = OnceLock::new();

/// Install the process-global transcode cache. Idempotent-ish: a second call is ignored.
pub fn install(cache: Arc<TranscodeCache>) {
    if GLOBAL.set(cache).is_err() {
        log::warn!("transcode cache already installed; ignoring second install");
    }
}

/// Wrap a transcode through the global cache if one is installed; otherwise transcode directly.
/// `params` must encode every runtime argument that changes the output (side/fps/byte-cap); use `""`
/// for transforms driven only by compile-time constants.
pub async fn cached<E, F, Fut>(
    input: &[u8],
    kind: TranscodeKind,
    params: &str,
    produce: F,
) -> Result<Vec<u8>, E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<u8>, E>>,
{
    match GLOBAL.get() {
        Some(cache) => cache.get_or_transcode(input, kind, params, produce).await,
        None => produce().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::*;

    /// A unique temp dir per test (no rand/clock needed): process id + a monotonic counter.
    fn temp_root() -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "teleporter-transcode-cache-{}-{n}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn second_call_with_same_input_reuses_without_reproducing() {
        let root = temp_root();
        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        let calls = AtomicUsize::new(0);
        let produce = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(b"transcoded-bytes".to_vec())
        };

        let first = cache
            .get_or_transcode(b"input", TranscodeKind::StickerWebp, "", produce)
            .await
            .unwrap();
        let second = cache
            .get_or_transcode(b"input", TranscodeKind::StickerWebp, "", produce)
            .await
            .unwrap();

        assert_eq!(first, b"transcoded-bytes");
        assert_eq!(second, b"transcoded-bytes");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "must transcode only once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn different_kind_params_or_input_are_distinct_entries() {
        let root = temp_root();
        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        let calls = AtomicUsize::new(0);
        let produce = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(vec![1, 2, 3])
        };

        cache
            .get_or_transcode(b"a", TranscodeKind::StickerWebp, "", produce)
            .await
            .unwrap();
        cache
            .get_or_transcode(b"b", TranscodeKind::StickerWebp, "", produce)
            .await
            .unwrap(); // different input
        cache
            .get_or_transcode(b"a", TranscodeKind::TgsToGif, "", produce)
            .await
            .unwrap(); // different kind
        cache
            .get_or_transcode(b"a", TranscodeKind::TgsToGif, "256x15", produce)
            .await
            .unwrap(); // different params

        assert_eq!(calls.load(Ordering::Relaxed), 4, "each is a distinct key");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn output_over_single_entry_cap_is_returned_but_not_cached() {
        let root = temp_root();
        let cache = TranscodeCache::new(&root, 4); // tiny cap
        let calls = AtomicUsize::new(0);
        let produce = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(vec![0u8; 100]) // over the 4-byte cap
        };

        let first = cache
            .get_or_transcode(b"big", TranscodeKind::WebmToGif, "", produce)
            .await
            .unwrap();
        let second = cache
            .get_or_transcode(b"big", TranscodeKind::WebmToGif, "", produce)
            .await
            .unwrap();

        assert_eq!(first.len(), 100);
        assert_eq!(second.len(), 100);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "over-cap output is not cached, so it re-transcodes"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn produce_error_is_not_cached() {
        let root = temp_root();
        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        let calls = AtomicUsize::new(0);

        let err = cache
            .get_or_transcode(b"x", TranscodeKind::StaticToGif, "", || async {
                calls.fetch_add(1, Ordering::Relaxed);
                Err::<Vec<u8>, _>("boom")
            })
            .await;
        assert_eq!(err, Err("boom"));

        let ok = cache
            .get_or_transcode(b"x", TranscodeKind::StaticToGif, "", || async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok::<_, &str>(vec![9])
            })
            .await
            .unwrap();
        assert_eq!(ok, vec![9]);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "the failed transcode must not be cached"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn empty_cached_file_is_a_miss_and_gets_repaired() {
        let root = temp_root();
        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        // Plant a zero-byte file at the exact cache path — the debris a power loss could leave
        // behind (rename journalled before the temp file's data blocks hit the disk).
        let (_, path) = cache.locate(TranscodeKind::StickerWebp, "", b"input");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();

        let calls = AtomicUsize::new(0);
        let bytes = cache
            .get_or_transcode(b"input", TranscodeKind::StickerWebp, "", || async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(b"repaired-bytes".to_vec())
            })
            .await
            .unwrap();

        assert_eq!(bytes, b"repaired-bytes", "an empty file must not be a hit");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "the empty entry must be re-transcoded"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"repaired-bytes",
            "the re-transcode must repair the poisoned entry in place"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A valid cache file name for a given shard suffix (last 2 hex of the 32-hex digest), so tests
    /// exercise the real `<tag>.<32hex>.<ext>` grammar the sweep recognises.
    fn cache_name(tag: &str, ext: &str, suffix: &str) -> String {
        let digest = format!("{:0>30}{suffix}", "");
        format!("{tag}.{digest}.{ext}")
    }

    #[tokio::test]
    async fn sweep_trims_over_budget_oldest_first() {
        let root = temp_root();
        let shard = root.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        // Three 100-byte files (300 total); a is oldest, c is newest. A FRESH `.tmp.*` in-flight write
        // must be left alone (it's reaped only once older than the grace).
        let names: Vec<String> = ["aa", "bb", "cc"]
            .iter()
            .map(|s| cache_name("sticker_webp", "webp", s))
            .collect();
        for (i, name) in names.iter().enumerate() {
            let path = shard.join(name);
            std::fs::write(&path, vec![0u8; 100]).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(base + Duration::from_secs(i as u64))
                .unwrap();
        }
        std::fs::write(shard.join(".tmp.123.0"), vec![0u8; 100]).unwrap();

        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        cache.sweep(250).await; // 300 > 250 -> evict the single oldest (aa) -> 200, then stop

        assert!(!shard.join(&names[0]).exists(), "oldest must be evicted");
        assert!(shard.join(&names[1]).exists());
        assert!(shard.join(&names[2]).exists());
        assert!(
            shard.join(".tmp.123.0").exists(),
            "fresh in-flight temp files must never be swept"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sweep_never_deletes_files_outside_its_grammar() {
        let root = temp_root();
        std::fs::create_dir_all(&root).unwrap();
        // A foreign file directly in root (depth 1 — the sweep only ever reaches depth 2).
        std::fs::write(root.join("teleporter.db"), vec![0u8; 1000]).unwrap();
        // Foreign files inside a valid 2-hex shard that do NOT match the cache's grammar.
        let shard = root.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("important.txt"), vec![0u8; 1000]).unwrap();
        std::fs::write(shard.join("static_gif.deadbeef.gif"), vec![0u8; 1000]).unwrap(); // wrong digest len
        std::fs::write(
            shard.join(cache_name("sticker_webp", "png", "aa")),
            vec![0u8; 1000],
        )
        .unwrap(); // ext not in any kind
        // A valid-looking cache file but inside a non-shard directory (name isn't 2 hex chars).
        let not_shard = root.join("config");
        std::fs::create_dir_all(&not_shard).unwrap();
        let valid_name = cache_name("sticker_webp", "webp", "aa");
        std::fs::write(not_shard.join(&valid_name), vec![0u8; 1000]).unwrap();

        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        cache.sweep(0).await; // budget 0 would evict every ELIGIBLE file

        assert!(
            root.join("teleporter.db").exists(),
            "root-level files are never touched"
        );
        assert!(
            shard.join("important.txt").exists(),
            "non-grammar names are never deleted"
        );
        assert!(
            shard.join("static_gif.deadbeef.gif").exists(),
            "a wrong-length digest is not cache grammar"
        );
        assert!(
            shard.join(cache_name("sticker_webp", "png", "aa")).exists(),
            "a tag/ext pair from no kind is not cache grammar"
        );
        assert!(
            not_shard.join(&valid_name).exists(),
            "files under a non-shard directory are never deleted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sweep_reclaims_legacy_16hex_entries() {
        let root = temp_root();
        let shard = root.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        // A legacy FNV-64 entry (16-hex digest) from before the key widened, plus a current 32-hex
        // entry. The legacy one is older, so it must be the one evicted.
        let legacy = "sticker_webp.00000000000000aa.webp"; // 16 hex
        let current = cache_name("sticker_webp", "webp", "bb"); // 32 hex
        std::fs::write(shard.join(legacy), vec![0u8; 200]).unwrap();
        std::fs::write(shard.join(&current), vec![0u8; 100]).unwrap();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(shard.join(legacy))
            .unwrap()
            .set_modified(base)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(shard.join(&current))
            .unwrap()
            .set_modified(base + Duration::from_secs(10))
            .unwrap();

        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        cache.sweep(100).await; // 300 > 100 -> evict the oldest (legacy, 200 bytes) -> 100, then stop

        assert!(
            !shard.join(legacy).exists(),
            "a legacy 16-hex entry must be counted and reclaimed, not orphaned outside the budget"
        );
        assert!(shard.join(&current).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sweep_reaps_stale_temp_writes_but_keeps_fresh_ones() {
        let root = temp_root();
        let shard = root.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        // Stale temp: backdated to the epoch -> provably older than the grace -> reaped.
        let stale = shard.join(".tmp.999.0");
        std::fs::write(&stale, vec![0u8; 10]).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        // Fresh temp: just written (real mtime ~now) -> within the grace -> survives.
        let fresh = shard.join(".tmp.999.1");
        std::fs::write(&fresh, vec![0u8; 10]).unwrap();

        let cache = TranscodeCache::new(&root, 8 * 1024 * 1024);
        cache.sweep(8 * 1024 * 1024).await; // under budget; the reap still runs

        assert!(!stale.exists(), "a stale orphaned temp must be reaped");
        assert!(fresh.exists(), "a fresh in-flight temp must survive");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[allow(unreachable_code)]
    async fn produce_panic_does_not_leak_the_inflight_gate() {
        let root = temp_root();
        let cache = Arc::new(TranscodeCache::new(&root, 8 * 1024 * 1024));
        let spawned = cache.clone();
        let handle = tokio::spawn(async move {
            spawned
                .get_or_transcode(b"boom", TranscodeKind::StickerWebp, "", || async {
                    panic!("transcode blew up");
                    Ok::<Vec<u8>, ()>(vec![])
                })
                .await
        });
        assert!(handle.await.is_err(), "the task must observe the panic");
        assert!(
            cache.in_flight.lock().unwrap().is_empty(),
            "a panicking produce must not leak its single-flight gate"
        );
        // The same key is still usable afterwards.
        let ok = cache
            .get_or_transcode(b"boom", TranscodeKind::StickerWebp, "", || async {
                Ok::<_, ()>(vec![7])
            })
            .await
            .unwrap();
        assert_eq!(ok, vec![7]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
