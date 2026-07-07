use std::io::{Cursor, Seek, SeekFrom, Write};
use std::process::Stdio;
use std::time::Duration;

use image::error::{LimitError, LimitErrorKind};
use image::{DynamicImage, ImageError, ImageFormat, ImageReader, Limits};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::{Instant, timeout, timeout_at};

pub const TELEGRAM_PHOTO_MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;
/// Telegram downscales (and lossily re-encodes) any photo whose longer side exceeds 2560px — a
/// 4000x2252 / 3.9 MB JPEG sent as a photo comes back as 2560x1441 / 457 KB. To preserve the
/// sender's original resolution and quality we send larger images as a *document* instead.
///
/// This is a quality threshold, NOT a hard API limit: Telegram will *accept* a photo up to
/// 10000 total / ratio 20 / 10 MB (`sendPhoto` docs), it just downscales it. Do not "relax" this
/// to those hard limits — that re-introduces the lossy downscale this guard exists to avoid.
pub const TELEGRAM_PHOTO_MAX_SIDE: u32 = 2560;

/// Telegram HARD-rejects (PHOTO_INVALID_DIMENSIONS, not a downscale) a photo whose longer side
/// exceeds 20× the shorter side. This is INDEPENDENT of the 2560 quality cap above: an image with
/// both sides <= 2560 can still be a thin 2560x100 banner / long QQ screenshot whose ratio > 20, and
/// the side cap does NOT subsume it. Such images must also degrade to a document or the send fails.
pub const TELEGRAM_PHOTO_MAX_ASPECT_RATIO: u32 = 20;

/// Upper bounds the image decoder may use while decoding untrusted media: total bytes it may
/// allocate, and the decoded dimensions. Guards against decompression / pixel bombs — a tiny
/// encoded file that decodes into an enormous bitmap — exhausting memory. Generous enough that no
/// legitimate avatar, Telegram photo, or sticker is rejected (a 2560×2560 RGBA photo is ~26 MiB,
/// well under the alloc cap).
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DECODE_SIDE: u32 = 16_384;

/// Worst-case bytes a decoded image occupies once expanded to RGBA8 (4 bytes/pixel). The decoder's
/// `max_alloc` bounds only the *source* colour-typed buffer (e.g. 1 byte/px for grayscale), so a
/// low-entropy grayscale pixel-bomb can pass decode yet blow up ~4x the moment a caller does
/// `to_rgba8()` (plus another copy on crop/resize). This caps that post-decode footprint. Kept at
/// the same budget as `MAX_DECODE_ALLOC_BYTES` so the stated "RGBA fits" invariant actually holds.
const MAX_DECODE_RGBA_BYTES: u64 = 128 * 1024 * 1024;

/// Whether an image of these dimensions, once expanded to RGBA8 (4 bytes/pixel), stays within
/// [`MAX_DECODE_RGBA_BYTES`]. Saturating so absurd dimensions can't wrap to a small value.
fn rgba_footprint_within_budget(width: u32, height: u32) -> bool {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
        <= MAX_DECODE_RGBA_BYTES
}

/// Decode an image from an in-memory buffer with explicit allocation + dimension limits. Use this
/// for any **untrusted** input instead of [`image::load_from_memory`], which has no decode limits
/// and will happily allocate the full bitmap of a pixel-bomb. The limits make such an input fail
/// with [`ImageError::Limits`] rather than OOM the process.
pub fn decode_image_within_limits(input: &[u8]) -> Result<DynamicImage, ImageError> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);

    let mut reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(ImageError::IoError)?;
    reader.limits(limits);
    let image = reader.decode()?;

    // The decoder's `max_alloc` only bounded the source-typed buffer; reject anything whose RGBA8
    // footprint would exceed the budget, so the `to_rgba8()` / crop / resize expansion every caller
    // performs stays bounded rather than turning a small grayscale file into hundreds of MiB.
    if !rgba_footprint_within_budget(image.width(), image.height()) {
        return Err(ImageError::Limits(LimitError::from_kind(
            LimitErrorKind::InsufficientMemory,
        )));
    }

    Ok(image)
}

/// Max wall-clock for a single ffmpeg invocation. Untrusted remote media can be crafted to
/// make ffmpeg hang; without this the lane job / refresh task would block forever and leak
/// the child process. 30s matches the avatar/OneBot call timeouts.
///
/// This 30s timeout intentionally exceeds the lane drain grace used at shutdown, so a transcode
/// still wedged when the lane drains is abandoned by the drain logic but is nonetheless reliably
/// killed by this timeout (or by runtime teardown).
pub const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

/// Cleanup grace for reaping a killed ffmpeg child on an error/timeout path. After `start_kill`
/// (SIGKILL) the child exits almost immediately, so this only bounds the reap so cleanup itself
/// can't hang; `kill_on_drop(true)` remains the backstop if even this elapses.
const FFMPEG_REAP_GRACE: Duration = Duration::from_secs(5);

/// Absolute upper bound on bytes collected from ffmpeg's stdout. Most conversions are tightly bounded
/// by their encode args (bitrate + duration), but `ffmpeg_video_to_gif` has no bitrate/duration cap —
/// a long input could stream a large GIF within the timeout window. This caps the in-memory output
/// and kills the child once exceeded, so a crafted/oversized conversion can't grow `wait_with_output`'s
/// buffer without limit. Generous enough for any legitimate sticker/voice
/// conversion (those are ≤ a few MB). A caller may pass a TIGHTER per-conversion cap (e.g. the
/// Telegram→remote sticker path caps GIF output at the media download budget so an enriched sticker
/// can never exceed the pipeline's pre-download resident reservation); the effective
/// cap is the minimum of the two.
const FFMPEG_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

pub fn transcode_to_webp(input: &[u8]) -> Result<Vec<u8>, TranscodeError> {
    transcode_image(input, ImageFormat::WebP, None)
}

pub fn transcode_to_png(input: &[u8]) -> Result<Vec<u8>, TranscodeError> {
    transcode_image(input, ImageFormat::Png, None)
}

/// Async wrapper around [`transcode_to_webp`] that runs the CPU-bound decode/encode on the blocking
/// pool. Image decode + re-encode is synchronous CPU work; running it inline on an async worker
/// thread would block that worker for the duration (CPU-heavy image
/// decode/resize/encode runs in spawn_blocking). Takes ownership because `spawn_blocking` needs a
/// `'static` closure.
pub async fn transcode_to_webp_blocking(input: Vec<u8>) -> Result<Vec<u8>, TranscodeError> {
    run_blocking_transcode(input, ImageFormat::WebP, None).await
}

/// Longer-side cap applied to a static sticker before the WebP encode (Telegram's sticker spec is
/// 512px on a side). This is only the STARTING size — [`transcode_sticker_webp`] shrinks further when
/// the lossless output would exceed [`STICKER_MAX_BYTES`].
const STICKER_MAX_SIDE: u32 = 512;
/// Dimension floor for the byte-fitting downscale loop, so a pathological high-entropy image still
/// yields a usable (if smaller) sticker rather than collapsing to a few pixels.
const STICKER_MIN_SIDE: u32 = 160;
/// The macOS native client (TelegramSwift `TelegramMediaFile.isStaticSticker`) renders a webp as a
/// sticker only when the document is STRICTLY smaller than 300 KiB; at or above this it falls back to
/// a downloadable-file row (mobile renders it inline regardless). This is far tighter than the 512 KB
/// sticker-spec limit, so the byte budget — not the 512px side — is the binding constraint.
const STICKER_MAX_BYTES: usize = 300 * 1024; // 307_200 — the isStaticSticker ceiling
/// Encode target, kept a margin under [`STICKER_MAX_BYTES`] (Telegram stores the document verbatim,
/// so our byte count is the size the client checks). Derived from the ceiling so they can't drift.
const STICKER_BYTE_TARGET: usize = STICKER_MAX_BYTES - 10 * 1024; // 296_960 (290 KiB)
/// Bound on the shrink-to-fit iterations; the geometric step converges in ~2 passes for real images.
const STICKER_FIT_MAX_ATTEMPTS: usize = 5;

/// Transcode sticker bytes to a Telegram-friendly static sticker: downscale (Lanczos3, never
/// upscaling) and LOSSLESS-WebP encode (the `image` crate's WebP encoder is lossless-only; any alpha
/// is preserved). Starts at `STICKER_MAX_SIDE` and shrinks the longer side until the lossless output
/// fits `STICKER_BYTE_TARGET`, because the macOS client only renders a webp as a sticker when the
/// document is under `STICKER_MAX_BYTES` — a full-res, or even a merely <512 KB, webp degrades to a
/// downloadable-file row there. Trading resolution for bytes keeps every pixel exact (fine at sticker
/// display size) and avoids a lossy-encoder dependency. Runs the CPU-bound work on the blocking pool.
pub async fn transcode_to_sticker_webp_blocking(input: Vec<u8>) -> Result<Vec<u8>, TranscodeError> {
    match tokio::task::spawn_blocking(move || transcode_sticker_webp(&input)).await {
        Ok(result) => result,
        Err(_join_error) => Err(TranscodeError::Panicked),
    }
}

fn transcode_sticker_webp(input: &[u8]) -> Result<Vec<u8>, TranscodeError> {
    let source = decode_image_within_limits(input)?;
    let mut side = source.width().max(source.height()).min(STICKER_MAX_SIDE);
    let mut output = encode_image(&resize_within(&source, side), ImageFormat::WebP, None)?;
    let mut attempts = 1;
    while output.len() > STICKER_BYTE_TARGET
        && side > STICKER_MIN_SIDE
        && attempts < STICKER_FIT_MAX_ATTEMPTS
    {
        // Lossless bytes scale ~ with pixel count (side²); step the side toward the target with a
        // safety factor, re-resampling from the source each pass so resize blur doesn't compound.
        let ratio = (STICKER_BYTE_TARGET as f64 / output.len() as f64).sqrt() * 0.95;
        side = ((f64::from(side) * ratio).floor() as u32).clamp(STICKER_MIN_SIDE, side - 1);
        output = encode_image(&resize_within(&source, side), ImageFormat::WebP, None)?;
        attempts += 1;
    }
    Ok(output)
}

/// Resize `image` to fit within `max_side`×`max_side` (longer side → `max_side`), preserving aspect
/// ratio. Returns a clone unchanged when it already fits — never upscales (a sub-cap sticker renders
/// fine and enlarging only adds bytes and blur). Lanczos3 matches the avatar/custom-emoji resamplers.
fn resize_within(image: &DynamicImage, max_side: u32) -> DynamicImage {
    if image.width().max(image.height()) <= max_side {
        return image.clone();
    }
    image.resize(max_side, max_side, image::imageops::FilterType::Lanczos3)
}

/// The pixel dimensions of an encoded image, read from its header alone (no full decode). Used to
/// stamp `DocumentAttributeImageSize` on an uploaded sticker so clients render it inline as a sticker
/// rather than as a downloadable file. Returns `None` for bytes that aren't a recognizable image.
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Async wrapper around [`transcode_to_png`] running the CPU-bound work on the blocking pool.
///
/// `max_output_bytes` bounds the FINAL encoded PNG returned by this function: re-encoding a sticker
/// into PNG can produce more bytes than the source (the input is compressed; PNG of a large bitmap
/// need not be). The Telegram→remote sticker path passes the media download cap so a transcoded
/// sticker that would exceed the pipeline's pre-download resident reservation is rejected (→ the
/// caller falls back to the un-transcoded source) instead of entering render/deliver.
/// The cap is applied at the project-owned output buffer via `CappedWriter` — that sink Vec never
/// grows past the cap.
///
/// SCOPE: this bounds the project's *output* buffer, NOT the whole encode. The `image`
/// PNG encoder (`png` crate's `write_image_data`) first materializes the complete compressed IDAT
/// into its own internal `Vec`, then writes that to our sink — so the encoder's internal compressed
/// buffer, like the decoded RGBA bitmap, is a per-lane transient bounded by the decode RGBA budget
/// (`MAX_DECODE_RGBA_BYTES` = 128 MiB), not by `max_download_bytes`. The cap therefore guarantees no
/// over-cap PNG is *delivered*, not that the encoder's peak resident is ≤ `max_download_bytes`.
pub async fn transcode_to_png_blocking(
    input: Vec<u8>,
    max_output_bytes: usize,
) -> Result<Vec<u8>, TranscodeError> {
    run_blocking_transcode(input, ImageFormat::Png, Some(max_output_bytes)).await
}

async fn run_blocking_transcode(
    input: Vec<u8>,
    format: ImageFormat,
    max_output_bytes: Option<usize>,
) -> Result<Vec<u8>, TranscodeError> {
    match tokio::task::spawn_blocking(move || transcode_image(&input, format, max_output_bytes))
        .await
    {
        Ok(result) => result,
        Err(_join_error) => Err(TranscodeError::Panicked),
    }
}

fn transcode_image(
    input: &[u8],
    format: ImageFormat,
    max_output_bytes: Option<usize>,
) -> Result<Vec<u8>, TranscodeError> {
    encode_image(
        &decode_image_within_limits(input)?,
        format,
        max_output_bytes,
    )
}

/// Encode an already-decoded image into `format`, bounding the project-owned output buffer at
/// `max_output_bytes` via [`CappedWriter`] (see its docs for the precise scope of that cap).
fn encode_image(
    image: &DynamicImage,
    format: ImageFormat,
    max_output_bytes: Option<usize>,
) -> Result<Vec<u8>, TranscodeError> {
    let mut writer = CappedWriter::new(max_output_bytes);
    match image.write_to(&mut writer, format) {
        Ok(()) => Ok(writer.into_inner()),
        // The cap aborted a write to the sink (the output buffer never grew past it); surface that as
        // OutputTooLarge, distinct from a genuine encode error.
        Err(_) if writer.overflowed => Err(TranscodeError::OutputTooLarge(writer.cap.unwrap_or(0))),
        Err(error) => Err(TranscodeError::Encode(error)),
    }
}

/// A `Write + Seek` adapter over an in-memory buffer that aborts the write the moment its OWN buffer
/// would grow past `cap` bytes, so the project-owned output buffer never holds more than `cap` — a cap
/// on the sink Vec, not a post-allocation length check. NOTE: this bounds
/// only the buffer it wraps; an encoder that fully materializes its output internally before writing
/// (e.g. the `png` crate builds the whole compressed IDAT in its own `Vec`, then writes it here) is
/// NOT bounded by this — that internal buffer is a separate transient. `cap == None` is unbounded
/// (behaves exactly like a bare `Cursor<Vec<u8>>`). On overflow it records `overflowed` and returns a
/// write error, which the image encoder propagates as an `IoError`; the caller maps that back to
/// [`TranscodeError::OutputTooLarge`].
struct CappedWriter {
    inner: Cursor<Vec<u8>>,
    cap: Option<usize>,
    overflowed: bool,
}

impl CappedWriter {
    fn new(cap: Option<usize>) -> Self {
        Self {
            inner: Cursor::new(Vec::new()),
            cap,
            overflowed: false,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.inner.into_inner()
    }
}

impl Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(cap) = self.cap {
            // The resident buffer length after this write (seeking back to patch a header does not
            // grow it). Reject BEFORE writing so the underlying Vec never holds more than `cap`.
            let pos = usize::try_from(self.inner.position()).unwrap_or(usize::MAX);
            let resident = pos
                .saturating_add(buf.len())
                .max(self.inner.get_ref().len());
            if resident > cap {
                self.overflowed = true;
                return Err(std::io::Error::other(
                    "transcoded output exceeded the resident cap",
                ));
            }
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for CappedWriter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

pub fn image_exceeds_telegram_photo_limits(bytes: &[u8], known_size: Option<u64>) -> bool {
    let file_size = known_size.unwrap_or(bytes.len() as u64);
    if file_size > TELEGRAM_PHOTO_MAX_FILE_SIZE {
        return true;
    }
    if let Ok((width, height)) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .and_then(|r| r.into_dimensions().map_err(std::io::Error::other))
        && (width > TELEGRAM_PHOTO_MAX_SIDE
            || height > TELEGRAM_PHOTO_MAX_SIDE
            || exceeds_telegram_photo_aspect_ratio(width, height))
    {
        return true;
    }
    false
}

/// Whether the longer side exceeds [`TELEGRAM_PHOTO_MAX_ASPECT_RATIO`]× the shorter — Telegram's HARD
/// `PHOTO_INVALID_DIMENSIONS` trigger ("Width and height ratio must be at most 20", sendPhoto docs).
/// Independent of the 2560 quality cap: a thin 2560x100 image is within the side cap but its 25.6:1
/// ratio is rejected. A zero side counts as invalid. `u64` math so a huge side cannot overflow before
/// the side cap (checked alongside) catches it.
fn exceeds_telegram_photo_aspect_ratio(width: u32, height: u32) -> bool {
    let shorter = u64::from(width.min(height));
    let longer = u64::from(width.max(height));
    shorter == 0 || longer > u64::from(TELEGRAM_PHOTO_MAX_ASPECT_RATIO) * shorter
}

/// Best-effort file extension for an encoded image, by content sniffing. Used so an oversized image
/// that degrades to a Telegram *document* still carries a real image filename (e.g. `image.jpg`) and
/// is rendered as a viewable image (preview/thumbnail) rather than an opaque `file.bin`.
pub fn image_extension(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::Gif) => "gif",
        Ok(image::ImageFormat::WebP) => "webp",
        Ok(image::ImageFormat::Bmp) => "bmp",
        Ok(image::ImageFormat::Tiff) => "tiff",
        _ => "jpg",
    }
}

pub fn is_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

/// Decoder memory budget for [`is_animated_gif`]'s metadata-only scan. The scan allocates almost
/// nothing itself (pixel data is skipped), BUT gif-0.13 buffers comment/application extension
/// sub-blocks through its memory limit — and the DEFAULT limit is 50 MB, so a crafted GIF carrying
/// one giant comment would balloon ~50 MB of unbudgeted heap per concurrent lane. Legitimate GIF
/// metadata (NETSCAPE loop block, XMP) is tiny; 1 MiB dwarfs it while capping the attack.
const GIF_SCAN_MEMORY_LIMIT_BYTES: u64 = 1024 * 1024;

/// True when the bytes are a GIF with at least TWO frames. Frame count is the discriminator on
/// purpose: Telegram's photo upload flattens animation, but a single-frame GIF renders identically
/// either way — and single-frame GIFs are routine here (our own TG→remote sticker path emits
/// transparent ones, see [`image_to_static_gif`]), so only genuinely animated GIFs should reroute
/// to an animated document. Structural scan only: frame pixel data is skipped
/// (`skip_frame_decoding`), never decompressed, and extension metadata is budget-capped
/// (`GIF_SCAN_MEMORY_LIMIT_BYTES`), so cost is linear in input size with no decompression-bomb
/// surface. Malformed/truncated/over-budget data counts only the frames readable before the
/// error — a broken GIF conservatively stays a photo.
pub fn is_animated_gif(bytes: &[u8]) -> bool {
    if !is_gif(bytes) {
        return false;
    }
    let mut options = gif::DecodeOptions::new();
    options.skip_frame_decoding(true);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        GIF_SCAN_MEMORY_LIMIT_BYTES.try_into().expect("non-zero"),
    ));
    let Ok(mut decoder) = options.read_info(Cursor::new(bytes)) else {
        return false;
    };
    let mut frames = 0_usize;
    while let Ok(Some(_)) = decoder.next_frame_info() {
        frames += 1;
        if frames >= 2 {
            return true;
        }
    }
    false
}

/// EBML magic — the container header shared by WEBM/MKV, what [`ffmpeg_gif_to_webm`] emits.
pub fn is_webm(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
}

/// RIFF/WEBP magic (`RIFF....WEBP`).
pub fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes[0..4] == *b"RIFF" && bytes[8..12] == *b"WEBP"
}

pub async fn ffmpeg_to_ogg_opus(input: &[u8]) -> Result<Vec<u8>, FfmpegError> {
    ffmpeg_convert(
        input,
        &[],
        &["-c:a", "libopus", "-b:a", "24K", "-f", "ogg", "pipe:1"],
        FFMPEG_MAX_OUTPUT_BYTES,
    )
    .await
}

const WAV_HEADER_LEN: usize = 44;
/// Sample rate of the WAV we hand NapCat — one of its `ALLOW_SAMPLE_RATE` values so its
/// `handleWavFile` uses the bytes directly without re-running ffmpeg.
const NAPCAT_WAV_SAMPLE_RATE: u32 = 24_000;

/// Telegram→QQ voice workaround. A Telegram voice note is OGG/Opus, which NapCat must transcode to
/// SILK for a QQ PTT — but NapCat (≤4.4.14) crashes silk-encoding any NON-silk PTT with a
/// `DataCloneError`, because it passes a non-cloneable `logger` to its ffmpeg piscina worker. Sending
/// a WAV instead makes NapCat take its `handleWavFile` direct path (no ffmpeg worker), so the voice
/// goes through. 24 kHz mono `s16le` matches a NapCat-allowed sample rate so it is used as-is.
///
/// ffmpeg cannot write a correct WAV header to a non-seekable pipe (the RIFF/data sizes would be
/// placeholders), so we decode to raw PCM and wrap it in a proper header ourselves — that way
/// NapCat's `getWavFileInfo` reads the right sample rate and data length.
pub async fn ffmpeg_to_wav(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, FfmpegError> {
    // Cap the PCM so the wrapped WAV (PCM + 44-byte header) still fits the caller's reservation.
    let pcm_cap = max_output_bytes
        .min(FFMPEG_MAX_OUTPUT_BYTES)
        .saturating_sub(WAV_HEADER_LEN);
    let pcm = ffmpeg_convert(
        input,
        &[],
        &["-ar", "24000", "-ac", "1", "-f", "s16le", "pipe:1"],
        pcm_cap,
    )
    .await?;
    Ok(wrap_pcm_s16le_as_wav(&pcm, NAPCAT_WAV_SAMPLE_RATE, 1))
}

/// Wraps signed-16-bit little-endian PCM in a standard 44-byte RIFF/WAVE header with correct sizes.
fn wrap_pcm_s16le_as_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    const BITS_PER_SAMPLE: u16 = 16;
    let block_align = channels * (BITS_PER_SAMPLE / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_len = pcm.len() as u32;

    let mut wav = Vec::with_capacity(WAV_HEADER_LEN + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // audio format = PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// Remote→Telegram: GIF 动图 sticker → webm（Telegram animated sticker 格式）
pub async fn ffmpeg_gif_to_webm(input: &[u8]) -> Result<Vec<u8>, FfmpegError> {
    ffmpeg_convert(
        input,
        &[],
        &[
            "-r",
            "30",
            "-t",
            "2.99",
            "-an",
            "-c:v",
            "libvpx-vp9",
            // VP9 (libvpx-vp9) defaults to the slowest setting (cpu-used 0, single-threaded), which
            // dominated the enrich stage (observed live: 4.4s for one sticker). These speed knobs cut
            // it to sub-second with negligible quality loss at 512px/3s/400Kbps: `cpu-used 5` is the
            // fastest level still in `good` mode (the default mode), and `row-mt`+`threads` enable
            // row-based multithreading. Rate is bitrate-capped (`-b:v 400K`) so faster encoding trades
            // a sliver of quality, NOT a bigger file. An unsupported flag would just fail the encode,
            // which falls back to the un-transcoded sticker.
            "-deadline",
            "good",
            "-cpu-used",
            "5",
            "-row-mt",
            "1",
            "-threads",
            "4",
            "-pix_fmt",
            "yuva420p",
            "-vf",
            "scale=512:512:force_original_aspect_ratio=decrease",
            "-b:v",
            "400K",
            "-f",
            "webm",
            "pipe:1",
        ],
        FFMPEG_MAX_OUTPUT_BYTES,
    )
    .await
}

/// Telegram→Remote: webm/video sticker → GIF（QQ/WeChat 能显示的格式）。
///
/// Telegram video stickers are VP9 WITH a real alpha channel (`alpha_mode=1`), but only the
/// `libvpx-vp9` decoder exposes that alpha as a `yuva420p` plane — ffmpeg's default internal `vp9`
/// decoder returns `yuv420p` with the alpha already composited onto white. So force `-c:v libvpx-vp9`
/// and key transparency on the REAL alpha (`palettegen=reserve_transparent` + `paletteuse=
/// alpha_threshold`), which reproduces the sticker's true alpha exactly. An earlier `colorkey=
/// 0xffffff` workaround keyed by COLOUR off the composited-white frame, which also punched transparent
/// holes through genuinely white/near-white CONTENT (measured on real stickers: ~29% of the white
/// pixels vanished) — glaring speckle over a dark client background. The alpha approach holes none.
///
/// `max_output_bytes` tightens the output cap below the absolute `FFMPEG_MAX_OUTPUT_BYTES`: the
/// sticker path passes the media download budget so an enriched (transcoded) sticker can never exceed
/// the pipeline's pre-download resident reservation — closing the post-enrich `true_up` grow window a
/// download-cap-only baseline would leave open. The effective cap is the minimum of
/// the two; on overflow the conversion fails and the caller falls back to the un-transcoded sticker.
pub async fn ffmpeg_video_to_gif(
    input: &[u8],
    max_output_bytes: usize,
    max_side: u32,
    fps: u32,
) -> Result<Vec<u8>, FfmpegError> {
    // Key transparency on the decoded alpha plane (hard 1-bit at threshold 128 — GIF has no partial
    // alpha), NOT on a colour. `reserve_transparent` keeps a dedicated transparent palette entry.
    let filter = format!(
        "[0:v]fps={fps},scale={max_side}:-1:flags=lanczos,split[s0][s1];\
         [s0]palettegen=reserve_transparent=1[p];[s1][p]paletteuse=alpha_threshold=128"
    );
    ffmpeg_convert(
        input,
        // `-c:v libvpx-vp9` is an INPUT decoder option (must precede `-i`): it decodes the VP9 alpha
        // plane the default `vp9` decoder drops.
        &["-c:v", "libvpx-vp9"],
        &[
            "-filter_complex",
            filter.as_str(),
            "-f",
            "gif",
            "-loop",
            "0",
            "pipe:1",
        ],
        max_output_bytes.min(FFMPEG_MAX_OUTPUT_BYTES),
    )
    .await
}

/// Telegram→Remote: static sticker (`image/webp`, transparent) → a single-frame transparent GIF.
/// WeChat shows a raw webp image segment as a downloadable *file*, and a PNG image segment has its
/// alpha flattened onto an opaque background by the client; a GIF image segment is shown inline AND
/// keeps transparency. webp carries straight (non-premultiplied) alpha, so edges keep their true
/// colour — GIF's 1-bit alpha only hard-cuts fully-transparent pixels, leaving hard but un-fringed
/// edges. Output capped at `max_output_bytes` like the other sticker transcodes.
pub async fn image_to_static_gif(
    input: Vec<u8>,
    max_output_bytes: usize,
) -> Result<Vec<u8>, TranscodeError> {
    match tokio::task::spawn_blocking(move || {
        image_to_static_gif_blocking(&input, max_output_bytes)
    })
    .await
    {
        Ok(result) => result,
        Err(_join_error) => Err(TranscodeError::Panicked),
    }
}

fn image_to_static_gif_blocking(
    input: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, TranscodeError> {
    let rgba = decode_image_within_limits(input)?.to_rgba8();
    // Decode limits cap each side at MAX_DECODE_SIDE (16_384), well within u16, but guard anyway.
    let width = u16::try_from(rgba.width())
        .map_err(|_| TranscodeError::Gif("width too large".to_owned()))?;
    let height = u16::try_from(rgba.height())
        .map_err(|_| TranscodeError::Gif("height too large".to_owned()))?;
    let mut data = rgba.into_raw();

    // Normalise for clean 1-bit GIF transparency. `gif::Frame::from_rgba_speed` keys transparency on
    // a SINGLE colour (the first fully-transparent pixel's RGB), so a webp whose `a==0` background
    // pixels carry varying RGB leaves most of them quantised to OPAQUE entries → a black background.
    // Force every fully-transparent pixel to one colour (0,0,0,0) so they all map to the single
    // transparent index, and nudge opaque pure-black to (1,1,1) so real black content doesn't collide
    // with that transparent colour and vanish.
    for px in data.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if px[0] == 0 && px[1] == 0 && px[2] == 0 {
            px[0] = 1;
            px[1] = 1;
            px[2] = 1;
        }
    }

    let cap = max_output_bytes.min(FFMPEG_MAX_OUTPUT_BYTES);
    let mut writer = CappedWriter::new(Some(cap));
    // Build the frame first (it quantizes the RGBA and reserves a transparent palette index), then
    // emit a SINGLE-frame GIF structured exactly like WeChat's own native transparent stickers
    // (verified against a real one): the frame's palette is promoted to the GLOBAL colour table and
    // the logical-screen background-colour index is pointed at the transparent entry. A GIF renderer
    // composites onto the background colour, so a default background index of 0 (an opaque palette
    // entry) showed through as black — pointing it at the transparent index is what renders the
    // sticker transparent. (An earlier multi-frame attempt was a red herring; WeChat's is 1 frame.)
    let mut frame = gif::Frame::from_rgba_speed(width, height, &mut data, 10);
    frame.dispose = gif::DisposalMethod::Any; // match WeChat's disposal=0
    let global_palette = frame.palette.take().unwrap_or_default();
    let transparent_index = frame.transparent;
    let encode_result = (|| -> Result<(), gif::EncodingError> {
        let mut encoder = gif::Encoder::new(&mut writer, width, height, &global_palette)?;
        encoder.write_frame(&frame)?;
        Ok(())
    })();
    match encode_result {
        Ok(()) => {
            let mut out = writer.into_inner();
            // Background-colour index is byte 11 of the logical screen descriptor; point it at the
            // transparent palette entry (matches WeChat's native transparent sticker GIFs).
            if let Some(index) = transparent_index
                && out.len() > 11
            {
                out[11] = index;
            }
            Ok(out)
        }
        Err(_) if writer.overflowed => Err(TranscodeError::OutputTooLarge(cap)),
        Err(error) => Err(TranscodeError::Gif(error.to_string())),
    }
}

/// Max bytes a gzipped `.tgs` may decompress to (a Lottie JSON). Guards against a decompression
/// bomb: a tiny `.tgs` could otherwise inflate to gigabytes of JSON. Real Telegram Lottie stickers
/// are a few hundred KB decompressed, so 16 MiB is generous.
const TGS_MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Max frames one `.tgs` render may emit. `totalframe()` comes straight from the untrusted Lottie
/// JSON: a crafted out-point would otherwise render for minutes-to-hours inside a non-cancellable
/// `spawn_blocking`, stalling the enrich lane while holding its endpoint reservation — the output
/// cap bounds that only loosely, because low-entropy frames compress to tens of bytes each. Real
/// Telegram stickers are ~3 s loops (≤180 frames); 3600 leaves two orders of magnitude headroom.
const TGS_MAX_RENDERED_FRAMES: usize = 3_600;

/// Wall-clock ceiling for one `.tgs` render, the second line of defense behind
/// `TGS_MAX_RENDERED_FRAMES`: per-frame cost varies with composition complexity (masks, gradients,
/// expressions), so a frame count alone does not bound time.
const TGS_MAX_RENDER_DURATION: Duration = Duration::from_secs(30);

/// Telegram→Remote: animated Lottie sticker (`.tgs` = gzipped Lottie JSON) → GIF (a format QQ can
/// show). `.tgs` is NOT a video container, so ffmpeg cannot decode it — Lottie needs a vector
/// renderer (rlottie). Decompresses the gzip (bounded by `TGS_MAX_DECOMPRESSED_BYTES` against a
/// zip bomb), renders frames sampled down to `fps` via rlottie at `max_side`×`max_side`, and encodes
/// a looping GIF whose output buffer is capped at `max_output_bytes` via `CappedWriter` — the same
/// resident-byte contract as [`ffmpeg_video_to_gif`]/[`transcode_to_png_blocking`]: on overflow the
/// conversion fails and the caller falls back to the un-transcoded sticker. CPU-bound and
/// uses the rlottie C library, so it runs on the blocking pool.
pub async fn tgs_to_gif(
    input: &[u8],
    max_output_bytes: usize,
    max_side: u32,
    fps: u32,
) -> Result<Vec<u8>, TranscodeError> {
    let input = input.to_vec();
    match tokio::task::spawn_blocking(move || {
        tgs_to_gif_blocking(&input, max_output_bytes, max_side, fps)
    })
    .await
    {
        Ok(result) => result,
        Err(_join_error) => Err(TranscodeError::Panicked),
    }
}

fn tgs_to_gif_blocking(
    input: &[u8],
    max_output_bytes: usize,
    max_side: u32,
    fps: u32,
) -> Result<Vec<u8>, TranscodeError> {
    // Bound the render surface BEFORE any work. The frame buffer below is `side² · 4` bytes of RGBA
    // and rlottie allocates an equal-sized surface, so an unbounded `max_side` would overflow the
    // multiply or OOM. Reuse the decode RGBA budget as the ceiling: the only caller (the media
    // enricher) already clamps to `MAX_STICKER_GIF_SIDE` ≪ this, so this guard just makes the public
    // fn safe for any caller. The budget keeps `side` ≤ ~5792, so the later `as u16` narrowing is
    // lossless and `side_usize * side_usize * 4` cannot overflow `usize`.
    if max_side == 0 || !rgba_footprint_within_budget(max_side, max_side) {
        return Err(TranscodeError::Tgs(format!(
            "sticker GIF side {max_side}px exceeds the render budget"
        )));
    }

    let json = decompress_tgs(input)?;

    // rlottie caches the PARSED animation under this key. A CONSTANT key (the old `"tgs"`) made every
    // `.tgs` reuse the FIRST sticker's cached animation, so different stickers produced byte-identical
    // GIFs ("sent a new sticker, the old one was delivered"). Key on the input content so each
    // distinct sticker is its own cache entry. (The legacy bridge keyed on the Telegram document id.)
    let cache_key = format!(
        "{:016x}",
        input
            .iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b))
                .wrapping_mul(0x0000_0100_0000_01b3))
    );
    let mut animation = rlottie::Animation::from_data(json, cache_key, ".")
        .ok_or_else(|| TranscodeError::Tgs("rlottie could not parse the Lottie data".to_owned()))?;

    let framerate = animation.framerate();
    let total_frames = animation.totalframe();
    if framerate <= 0.0 || total_frames == 0 {
        return Err(TranscodeError::Tgs("animation has no frames".to_owned()));
    }
    // Sample down to the target GIF frame rate; GIF frame delay is in centiseconds (1/100 s).
    let frame_step = (framerate / fps as f64).round().max(1.0) as usize;
    let delay = ((100.0 * frame_step as f64) / framerate).round().max(1.0) as u16;

    let rendered_frames = total_frames.div_ceil(frame_step);
    if rendered_frames > TGS_MAX_RENDERED_FRAMES {
        return Err(TranscodeError::Tgs(format!(
            "animation would render {rendered_frames} frames (cap {TGS_MAX_RENDERED_FRAMES}); \
             rejecting a crafted or pathological .tgs"
        )));
    }
    let render_deadline = std::time::Instant::now() + TGS_MAX_RENDER_DURATION;

    let side_usize = max_side as usize;
    let side = max_side as u16;
    let cap = max_output_bytes.min(FFMPEG_MAX_OUTPUT_BYTES);
    let mut writer = CappedWriter::new(Some(cap));

    // Encode inside an IIFE so the encoder (which borrows `writer`) is dropped before we read
    // `writer.overflowed` / take the buffer — mirroring `transcode_image`'s cap handling. The
    // deadline flag rides outside the closure because it is not a `gif::EncodingError`.
    let mut deadline_exceeded = false;
    let encode_result = (|| -> Result<(), gif::EncodingError> {
        let mut encoder = gif::Encoder::new(&mut writer, side, side, &[])?;
        encoder.set_repeat(gif::Repeat::Infinite)?;

        let mut surface = rlottie::Surface::new(rlottie::Size::new(side_usize, side_usize));
        let mut rgba = vec![0u8; side_usize * side_usize * 4];
        let mut frame = 0;
        while frame < total_frames {
            // Checked BOTH before and after each frame's work: the pre-check refuses to START a
            // render cycle on an already-expired budget (setup or scheduling may have consumed
            // it), and the post-check catches the frame that CROSSES the deadline — including
            // when it is also the last one, which a pre-check alone would let return Ok.
            // Best-effort by construction — a single render() call that never returns cannot be
            // preempted from safe Rust; a true ceiling would need a killable process boundary.
            if std::time::Instant::now() >= render_deadline {
                deadline_exceeded = true;
                break;
            }
            animation.render(frame, &mut surface);
            bgra_to_rgba(surface.data_as_bytes(), &mut rgba);
            let mut gif_frame = gif::Frame::from_rgba_speed(side, side, &mut rgba, 10);
            gif_frame.delay = delay;
            gif_frame.dispose = gif::DisposalMethod::Background;
            encoder.write_frame(&gif_frame)?;
            frame += frame_step;
            if std::time::Instant::now() >= render_deadline {
                deadline_exceeded = true;
                break;
            }
        }
        Ok(())
    })();

    match encode_result {
        Ok(()) if deadline_exceeded => Err(TranscodeError::Tgs(format!(
            "render exceeded the {TGS_MAX_RENDER_DURATION:?} wall-clock cap; \
             rejecting a crafted or pathological .tgs"
        ))),
        Ok(()) => Ok(writer.into_inner()),
        // The cap aborted a write to the sink (the output buffer never grew past it).
        Err(_) if writer.overflowed => Err(TranscodeError::OutputTooLarge(cap)),
        Err(error) => Err(TranscodeError::Tgs(error.to_string())),
    }
}

/// Decompress a gzipped `.tgs`, rejecting a decompression bomb past [`TGS_MAX_DECOMPRESSED_BYTES`]
/// (the legacy converter used an unbounded `io::copy`). Reads one byte past the cap so an
/// over-the-limit stream is detected rather than silently truncated.
fn decompress_tgs(input: &[u8]) -> Result<Vec<u8>, TranscodeError> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(input)
        .take(TGS_MAX_DECOMPRESSED_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|error| TranscodeError::Tgs(format!("failed to gunzip .tgs: {error}")))?;
    if out.len() > TGS_MAX_DECOMPRESSED_BYTES {
        return Err(TranscodeError::OutputTooLarge(TGS_MAX_DECOMPRESSED_BYTES));
    }
    Ok(out)
}

/// Convert rlottie's premultiplied **BGRA** surface bytes into the straight-alpha **RGBA** the `gif`
/// encoder wants. Fully transparent pixels (`a == 0`) stay transparent; every other pixel is
/// **un-premultiplied** (`c * 255 / a`) back to its true colour and emitted opaque.
///
/// GIF only has 1-bit alpha — the `gif` encoder turns any `a > 0` pixel fully opaque — so emitting
/// rlottie's premultiplied RGB as-is would render anti-aliased edges (whose RGB is scaled down by
/// their partial alpha) as a dark/black fringe. Un-premultiplying recovers the real edge colour.
/// (The legacy converter did NOT do this and so had the same dark fringe.)
///
/// `gif::Frame::from_rgba_speed` keys transparency on a SINGLE colour — here the fully-transparent
/// pixels, all forced to (0,0,0). Opaque pure black would quantise to that same (0,0,0) and VANISH
/// into transparent speckle scattered across the frame (black outlines / dark areas punching holes,
/// glaringly so over a dark client background), so nudge opaque pure black to (1,1,1). This mirrors
/// `image_to_static_gif`'s fix; the animated path previously lacked it (as did the legacy converter).
fn bgra_to_rgba(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        let (b, g, r, a) = (s[0], s[1], s[2], s[3]);
        if a == 0 {
            d.copy_from_slice(&[0, 0, 0, 0]);
        } else {
            let unmul = |c: u8| ((c as u16 * 255) / a as u16).min(255) as u8;
            let (r, g, b) = (unmul(r), unmul(g), unmul(b));
            let (r, g, b) = if (r, g, b) == (0, 0, 0) {
                (1, 1, 1)
            } else {
                (r, g, b)
            };
            d.copy_from_slice(&[r, g, b, 255]);
        }
    }
}

/// Kill an ffmpeg child on an error/timeout path and *best-effort* reap it within a bounded cleanup
/// grace, then stop the stderr drain. This narrows the zombie window vs relying only on
/// `kill_on_drop`, but does NOT guarantee the process is reaped — if SIGKILL doesn't take within
/// [`FFMPEG_REAP_GRACE`] we log and fall back to Tokio's `kill_on_drop` background terminate/reap.
async fn kill_and_reap(
    mut child: tokio::process::Child,
    stderr_drain: tokio::task::JoinHandle<std::io::Result<u64>>,
) {
    if let Err(error) = child.start_kill() {
        log::warn!("failed to signal kill to a wedged ffmpeg child: {error}");
    }
    match timeout(FFMPEG_REAP_GRACE, child.wait()).await {
        Ok(Ok(_status)) => {}
        Ok(Err(error)) => log::warn!("error awaiting killed ffmpeg child: {error}"),
        Err(_elapsed) => log::warn!(
            "ffmpeg did not exit within {FFMPEG_REAP_GRACE:?} after kill; falling back to kill_on_drop background reap"
        ),
    }
    stderr_drain.abort();
}

async fn ffmpeg_convert(
    input: &[u8],
    pre_input_args: &[&str],
    extra_args: &[&str],
    max_output_bytes: usize,
) -> Result<Vec<u8>, FfmpegError> {
    // The main work — temp-file write, output collection, and the post-EOF wait — is bounded by the
    // `FFMPEG_TIMEOUT` deadline below. On any cap/error/timeout path the child is killed and reaped
    // best-effort within an ADDITIONAL `FFMPEG_REAP_GRACE` (`kill_and_reap`), so the worst-case total
    // is ~`FFMPEG_TIMEOUT + FFMPEG_REAP_GRACE`, not `FFMPEG_TIMEOUT`; `kill_on_drop(true)` is the
    // backstop if even the grace elapses. The synchronous `NamedTempFile::new()`
    // and `Command::spawn()` are not themselves under the async deadline.
    let deadline = Instant::now() + FFMPEG_TIMEOUT;

    let temp = tempfile::NamedTempFile::new().map_err(FfmpegError::TempFile)?;
    let path = temp.path().to_owned();
    match timeout_at(deadline, tokio::fs::write(&path, input)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(FfmpegError::TempFile(error)),
        Err(_elapsed) => return Err(FfmpegError::Timeout(FFMPEG_TIMEOUT)),
    }

    // `pre_input_args` go BEFORE `-i` (input options, e.g. a forced decoder); `extra_args` go after
    // (output/filter options). ffmpeg is position-sensitive: `-c:v libvpx-vp9` as a DECODER must
    // precede its input, whereas after `-i` the same flag would select an ENCODER.
    let mut args: Vec<&str> = Vec::with_capacity(pre_input_args.len() + 2 + extra_args.len());
    args.extend_from_slice(pre_input_args);
    args.push("-i");
    args.push(path.to_str().unwrap_or(""));
    args.extend_from_slice(extra_args);

    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(FfmpegError::Spawn)?;

    let stdout = child.stdout.take().expect("ffmpeg stdout was piped");
    let mut stderr = child.stderr.take().expect("ffmpeg stderr was piped");
    // Drain stderr concurrently into the void: we only need the exit code, and a full stderr pipe
    // would otherwise block ffmpeg (it stops writing stdout → we'd wait on stdout forever).
    let stderr_drain =
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });

    let collected = match timeout_at(deadline, read_to_cap(stdout, max_output_bytes)).await {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) => {
            kill_and_reap(child, stderr_drain).await;
            return Err(FfmpegError::OutputTooLarge(max_output_bytes));
        }
        Ok(Err(error)) => {
            kill_and_reap(child, stderr_drain).await;
            return Err(FfmpegError::Spawn(error));
        }
        Err(_elapsed) => {
            kill_and_reap(child, stderr_drain).await;
            return Err(FfmpegError::Timeout(FFMPEG_TIMEOUT));
        }
    };

    // stdout reached EOF within the deadline; still bound the reap so a process wedged AFTER
    // closing stdout is killed-and-reaped rather than awaited forever.
    let status = match timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            stderr_drain.abort();
            return Err(FfmpegError::Spawn(error));
        }
        Err(_elapsed) => {
            kill_and_reap(child, stderr_drain).await;
            return Err(FfmpegError::Timeout(FFMPEG_TIMEOUT));
        }
    };
    // The process has exited, so stderr is at EOF and the drain finishes promptly; still bound it so
    // a lingering drain task cannot outlive the deadline.
    let _ = timeout_at(deadline, stderr_drain).await;
    if !status.success() {
        return Err(FfmpegError::Exit(status.code()));
    }
    Ok(collected)
}

/// Read `reader` to EOF into a `Vec`, returning `Ok(None)` as soon as the accumulated size would
/// exceed `cap` (so the caller can kill the producer). `Ok(Some(bytes))` on clean EOF within the cap.
async fn read_to_cap<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            return Ok(Some(out));
        }
        if out.len().saturating_add(read) > cap {
            return Ok(None);
        }
        out.extend_from_slice(&buf[..read]);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TranscodeError {
    #[error("failed to decode image: {0}")]
    Decode(#[from] image::ImageError),

    #[error("failed to encode image: {0}")]
    Encode(image::ImageError),

    #[error("transcoded image output exceeded the {0}-byte cap")]
    OutputTooLarge(usize),

    #[error("failed to convert .tgs animated sticker: {0}")]
    Tgs(String),

    #[error("failed to encode GIF: {0}")]
    Gif(String),

    #[error("image transcode task panicked or was cancelled")]
    Panicked,
}

#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    #[error("failed to create temp file: {0}")]
    TempFile(std::io::Error),

    #[error("failed to spawn ffmpeg: {0}")]
    Spawn(std::io::Error),

    #[error("ffmpeg exited with code {0:?}")]
    Exit(Option<i32>),

    #[error("ffmpeg timed out after {0:?}")]
    Timeout(Duration),

    #[error("ffmpeg output exceeded the {0}-byte cap")]
    OutputTooLarge(usize),
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageError, ImageFormat, RgbaImage};

    use super::*;

    #[test]
    fn tgs_to_gif_rejects_oversized_side_before_decode() {
        // The render guard fires before decompress, so the junk input never matters: an out-of-budget
        // side must be rejected rather than allocating side²·4 bytes of RGBA (50_000² · 4 ≈ 10 GiB).
        let err = tgs_to_gif_blocking(b"not really a tgs", 1024, 50_000, 15).unwrap_err();
        assert!(matches!(err, TranscodeError::Tgs(msg) if msg.contains("render budget")));
    }

    #[test]
    fn bgra_to_rgba_keeps_opaque_black_off_the_transparent_key() {
        // Input is rlottie's premultiplied BGRA (byte order b, g, r, a).
        let src = [
            0, 0, 0, 0, // fully transparent -> the single (0,0,0,0) transparent key
            0, 0, 0,
            255, // opaque pure black -> MUST nudge to (1,1,1) or it vanishes into the key
            255, 255, 255, 255, // opaque white -> preserved
            128, 128, 128,
            128, // 50%-alpha white edge (premultiplied) -> un-premultiplied true white
        ];
        let mut dst = [0u8; 16];
        bgra_to_rgba(&src, &mut dst);
        assert_eq!(
            &dst[0..4],
            &[0, 0, 0, 0],
            "fully transparent stays transparent"
        );
        assert_eq!(
            &dst[4..8],
            &[1, 1, 1, 255],
            "opaque black is nudged off (0,0,0) so it does not collide with the transparent key"
        );
        assert_eq!(&dst[8..12], &[255, 255, 255, 255], "opaque white preserved");
        assert_eq!(
            &dst[12..16],
            &[255, 255, 255, 255],
            "a partial-alpha edge is un-premultiplied back to its true colour, emitted opaque"
        );
    }

    #[test]
    fn sniffs_webp_and_webm_container_magic() {
        assert!(is_webp(&webp_bytes()));
        assert!(is_webp(b"RIFF\0\0\0\0WEBP"));
        assert!(!is_webp(b"RIFF\0\0\0\0WAVE"));
        assert!(!is_webp(b"RIFF\0\0\0\0WEB")); // 11 bytes: too short to carry the WEBP tag
        assert!(!is_webp(&png_bytes(1, 1)));

        assert!(is_webm(&[0x1A, 0x45, 0xDF, 0xA3, 0x42]));
        assert!(!is_webm(b"GIF89a"));
        assert!(!is_webm(&[]));
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::new(width, height);
        let mut buffer = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut buffer, ImageFormat::Png)
            .unwrap();
        buffer.into_inner()
    }

    fn webp_bytes() -> Vec<u8> {
        transcode_to_webp(&png_bytes(1, 1)).unwrap()
    }

    fn gray_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = image::GrayImage::new(width, height);
        let mut buffer = Cursor::new(Vec::new());
        image::DynamicImage::ImageLuma8(image)
            .write_to(&mut buffer, ImageFormat::Png)
            .unwrap();
        buffer.into_inner()
    }

    fn gif_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, image::Rgba([200, 50, 50, 255]));
        let mut buffer = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut buffer, ImageFormat::Gif)
            .unwrap();
        buffer.into_inner()
    }

    /// A deterministic high-entropy (near-incompressible) opaque RGBA PNG — stands in for a detailed
    /// photo-style 表情 whose lossless WebP at 512px would blow past the macOS sticker byte ceiling.
    fn noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut image = RgbaImage::new(width, height);
        for (x, y, px) in image.enumerate_pixels_mut() {
            let v = x
                .wrapping_mul(2_654_435_761)
                .wrapping_add(y.wrapping_mul(40_503))
                .rotate_left(13)
                ^ y.wrapping_mul(2_246_822_519);
            *px = image::Rgba([(v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, 255]);
        }
        let mut buffer = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut buffer, ImageFormat::Png)
            .unwrap();
        buffer.into_inner()
    }

    #[test]
    fn wrap_pcm_s16le_as_wav_writes_a_correct_24k_mono_header() {
        let pcm = vec![1u8, 2, 3, 4, 5, 6, 7, 8]; // 8 bytes = 4 samples
        let wav = wrap_pcm_s16le_as_wav(&pcm, 24_000, 1);

        assert_eq!(wav.len(), WAV_HEADER_LEN + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 8);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16); // PCM fmt size
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000); // sample rate
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 48_000); // byte rate = 24000*2
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2); // block align
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16); // bits
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8); // data len
        assert_eq!(&wav[44..], pcm.as_slice());
    }

    // Requires the system ffmpeg binary, installed explicitly by the CI workflow
    // (.github/workflows/ci.yml "Install system deps") and the Dockerfile.
    #[tokio::test]
    async fn ffmpeg_to_wav_resamples_to_24k_mono_pcm() {
        // A valid 48 kHz stereo WAV of 0.1s silence; ffmpeg must resample it to 24 kHz mono and the
        // result must carry a NapCat-acceptable header (24 kHz so handleWavFile uses it directly).
        let input = wrap_pcm_s16le_as_wav(&vec![0u8; 48_000 * 2 * 2 / 10], 48_000, 2);
        let wav = ffmpeg_to_wav(&input, FFMPEG_MAX_OUTPUT_BYTES)
            .await
            .unwrap();

        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000); // 24 kHz
        // Header data length matches the actual PCM payload (the whole point of wrapping ourselves).
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(data_len, wav.len() - WAV_HEADER_LEN);
    }

    #[test]
    fn is_gif_detects_gif87a() {
        assert!(is_gif(b"GIF87a\x00\x00"));
    }

    #[test]
    fn is_gif_detects_gif89a() {
        assert!(is_gif(b"GIF89a\x00\x00"));
    }

    #[test]
    fn is_gif_rejects_png() {
        assert!(!is_gif(&png_bytes(1, 1)));
    }

    /// A GIF with `frames` frames, encoded like the production single-frame path (local palettes
    /// via `Frame::from_rgba_speed`), varying pixel content per frame.
    fn animated_gif_bytes(width: u16, height: u16, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = gif::Encoder::new(&mut out, width, height, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for index in 0..frames {
            let mut rgba: Vec<u8> = (0..width as usize * height as usize)
                .flat_map(|_| [(index as u8).wrapping_mul(40), 100, 150, 255])
                .collect();
            let frame = gif::Frame::from_rgba_speed(width, height, &mut rgba, 10);
            encoder.write_frame(&frame).unwrap();
        }
        drop(encoder);
        out
    }

    #[test]
    fn is_animated_gif_detects_multi_frame_gif() {
        assert!(is_animated_gif(&animated_gif_bytes(4, 4, 2)));
    }

    #[test]
    fn is_animated_gif_rejects_single_frame_gif() {
        // Both encoder flavors: the gif-crate path (what our TG→WeChat sticker transcode emits)
        // and the image-crate path.
        assert!(!is_animated_gif(&animated_gif_bytes(4, 4, 1)));
        assert!(!is_animated_gif(&gif_bytes(4, 4)));
    }

    #[test]
    fn is_animated_gif_rejects_non_gif() {
        assert!(!is_animated_gif(&png_bytes(1, 1)));
        assert!(!is_animated_gif(b"not an image"));
    }

    #[test]
    fn is_animated_gif_tolerates_truncation() {
        // Cut mid-header/first-frame: the scan must degrade to false, never panic or loop.
        let full = animated_gif_bytes(4, 4, 2);
        assert!(!is_animated_gif(&full[..30.min(full.len())]));
    }

    /// `animated_gif_bytes` with a comment extension of `comment_len` bytes spliced in after the
    /// header: signature (6) + logical screen descriptor (7) + the global color table the packed
    /// field flags (the encoder writes a padded GCT even for an empty palette). The under-budget
    /// assertion below guards the splice-point math.
    fn gif_with_comment(frames: usize, comment_len: usize) -> Vec<u8> {
        let base = animated_gif_bytes(4, 4, frames);
        let packed = base[10];
        let mut header_end = 13;
        if packed & 0x80 != 0 {
            header_end += 3 * (1_usize << ((packed & 0b111) + 1));
        }
        let mut out = Vec::with_capacity(base.len() + comment_len + comment_len / 255 + 16);
        out.extend_from_slice(&base[..header_end]);
        out.extend_from_slice(&[0x21, 0xFE]);
        let mut remaining = comment_len;
        while remaining > 0 {
            let chunk = remaining.min(255);
            out.push(chunk as u8);
            out.extend(std::iter::repeat_n(b'x', chunk));
            remaining -= chunk;
        }
        out.push(0x00);
        out.extend_from_slice(&base[header_end..]);
        out
    }

    #[test]
    fn is_animated_gif_budget_caps_a_giant_comment_extension() {
        // gif-0.13 buffers extension sub-blocks through its decoder memory limit; the scan's 1 MiB
        // budget must stop a crafted multi-MiB comment (degrade to false — photo path — never
        // balloon the heap), while a normal-sized comment sails through.
        assert!(!is_animated_gif(&gif_with_comment(2, 3 * 1024 * 1024)));
        assert!(is_animated_gif(&gif_with_comment(2, 10 * 1024)));
    }

    #[test]
    fn transcode_to_webp_converts_png() {
        let input = png_bytes(2, 2);
        let output = transcode_to_webp(&input).unwrap();
        assert_eq!(&output[..4], b"RIFF");
        assert_eq!(&output[8..12], b"WEBP");
    }

    #[test]
    fn transcode_to_webp_roundtrips_webp() {
        let input = webp_bytes();
        let output = transcode_to_webp(&input).unwrap();
        assert_eq!(&output[..4], b"RIFF");
        assert_eq!(&output[8..12], b"WEBP");
    }

    #[test]
    fn transcode_to_sticker_webp_downscales_oversized_keeping_aspect() {
        // A full-resolution sticker (longer side > 512) must be downscaled so the longer side lands on
        // exactly 512, aspect preserved — that is what keeps the lossless output under the client
        // sticker limits and renders it as a sticker (not a file) on the macOS client.
        let output = transcode_sticker_webp(&png_bytes(1024, 768)).unwrap();
        assert_eq!(&output[..4], b"RIFF");
        assert_eq!(&output[8..12], b"WEBP");
        let decoded = image::load_from_memory(&output).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (512, 384));
    }

    #[test]
    fn transcode_to_sticker_webp_does_not_upscale_small_input() {
        // A sub-512px sticker renders fine; enlarging it only adds bytes and blur, so dimensions are
        // left untouched when the longer side is already within the cap.
        let output = transcode_sticker_webp(&png_bytes(300, 200)).unwrap();
        let decoded = image::load_from_memory(&output).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (300, 200));
    }

    #[test]
    fn transcode_to_sticker_webp_preserves_alpha_through_downscale() {
        // `png_bytes` builds a fully-transparent RGBA image; the lossless WebP encode must keep the
        // alpha channel so a transparent sticker stays transparent (the whole reason we don't flatten
        // to JPEG).
        let output = transcode_sticker_webp(&png_bytes(640, 640)).unwrap();
        let decoded = image::load_from_memory(&output).unwrap();
        assert!(
            decoded.color().has_alpha(),
            "the transcoded sticker must retain its alpha channel"
        );
        assert_eq!((decoded.width(), decoded.height()), (512, 512));
    }

    #[test]
    fn image_dimensions_reads_encoded_image_or_none() {
        assert_eq!(image_dimensions(&png_bytes(7, 5)), Some((7, 5)));
        assert_eq!(image_dimensions(&[0, 1, 2, 3]), None);
    }

    #[test]
    fn transcode_to_sticker_webp_shrinks_under_the_macos_size_ceiling() {
        // A detailed image whose lossless webp at 512px exceeds the macOS isStaticSticker 300 KiB
        // ceiling must be shrunk under it, otherwise the macOS client renders it as a file, not a
        // sticker. (A 512px noisy lossless webp is ~0.6-0.8 MB, well over the ceiling.)
        let output = transcode_sticker_webp(&noisy_png(1024, 1024)).unwrap();
        assert!(
            output.len() < STICKER_MAX_BYTES,
            "sticker is {} bytes, must be < the macOS {}-byte isStaticSticker ceiling",
            output.len(),
            STICKER_MAX_BYTES
        );
        let decoded = image::load_from_memory(&output).unwrap();
        assert!(decoded.width().max(decoded.height()) <= STICKER_MAX_SIDE);
        assert!(decoded.width().max(decoded.height()) >= STICKER_MIN_SIDE);
    }

    #[test]
    fn transcode_to_webp_returns_error_for_invalid_bytes() {
        let result = transcode_to_webp(&[0, 1, 2, 3]);
        assert!(matches!(result, Err(TranscodeError::Decode(_))));
    }

    #[test]
    fn decode_image_within_limits_accepts_a_normal_image() {
        assert!(decode_image_within_limits(&png_bytes(8, 8)).is_ok());
    }

    #[test]
    fn decode_image_within_limits_accepts_gif_first_frame() {
        // QQ animated avatars arrive as GIF; both the custom-emoji badge renderer and the avatar
        // dHash decode through here. Without the image crate's `gif` feature this failed with "The
        // image format Gif is not supported", leaving those senders un-badged. The decoder returns
        // the first frame, which is exactly what a static badge / perceptual hash needs.
        let gif = gif_bytes(6, 4);
        let image = decode_image_within_limits(&gif).expect("a GIF must decode (first frame)");
        assert_eq!((image.width(), image.height()), (6, 4));
    }

    #[tokio::test]
    async fn transcode_to_webp_blocking_matches_the_sync_path() {
        let input = png_bytes(4, 4);
        let on_blocking_pool = transcode_to_webp_blocking(input.clone()).await.unwrap();
        let inline = transcode_to_webp(&input).unwrap();
        assert_eq!(on_blocking_pool, inline);
    }

    #[tokio::test]
    async fn transcode_to_png_blocking_within_the_cap_succeeds() {
        // A generous cap leaves the PNG re-encode unchanged.
        let input = png_bytes(8, 8);
        let capped = transcode_to_png_blocking(input.clone(), 64 * 1024)
            .await
            .unwrap();
        let inline = transcode_to_png(&input).unwrap();
        assert_eq!(capped, inline);
    }

    #[tokio::test]
    async fn transcode_to_png_blocking_rejects_output_above_the_cap() {
        // The Telegram→remote sticker path caps the PNG output at the media download
        // budget so an enriched sticker can never exceed its pre-download resident reservation. A
        // 1-byte cap forces the overflow; the caller then falls back to the un-transcoded source.
        let input = png_bytes(16, 16);
        let result = transcode_to_png_blocking(input, 1).await;
        assert!(matches!(result, Err(TranscodeError::OutputTooLarge(1))));
    }

    #[test]
    fn capped_writer_aborts_before_the_buffer_grows_past_the_cap() {
        // The cap is a RESIDENT cap enforced at the write boundary, not a post-hoc
        // length check — the underlying buffer must never hold more than `cap` bytes even transiently.
        let mut writer = CappedWriter::new(Some(10));
        assert!(writer.write_all(&[0u8; 8]).is_ok());
        // A write that would push the buffer to 16 bytes is rejected BEFORE any bytes are appended.
        assert!(writer.write_all(&[0u8; 8]).is_err());
        assert!(writer.overflowed);
        assert!(
            writer.inner.get_ref().len() <= 10,
            "the buffer must never grow past the cap, only reject the over-cap write",
        );
    }

    #[test]
    fn capped_writer_unbounded_behaves_like_a_plain_cursor() {
        // cap == None must not change behavior (the WebP path passes None).
        let mut writer = CappedWriter::new(None);
        assert!(writer.write_all(&[7u8; 4096]).is_ok());
        assert!(!writer.overflowed);
        assert_eq!(writer.into_inner(), vec![7u8; 4096]);
    }

    #[tokio::test]
    async fn read_to_cap_returns_all_bytes_within_the_cap() {
        let data = vec![7u8; 1000];
        let collected = read_to_cap(&data[..], 4096).await.unwrap();
        assert_eq!(collected, Some(data));
    }

    #[tokio::test]
    async fn read_to_cap_signals_overflow_once_past_the_cap() {
        // Models a runaway ffmpeg output: the collector stops and reports overflow (so the caller
        // kills the child) rather than buffering without limit.
        let data = vec![7u8; 5000];
        let collected = read_to_cap(&data[..], 4096).await.unwrap();
        assert_eq!(collected, None);
    }

    #[test]
    fn decode_image_within_limits_rejects_oversized_dimensions() {
        // A declared width past MAX_DECODE_SIDE is rejected at the limit check before the full
        // bitmap is allocated — the pixel-bomb guard, rather than decoding it into memory.
        let bytes = png_bytes(MAX_DECODE_SIDE + 1, 1);
        assert!(matches!(
            decode_image_within_limits(&bytes),
            Err(ImageError::Limits(_))
        ));
    }

    #[test]
    fn decode_image_within_limits_rejects_grayscale_rgba_bomb() {
        // A 16384x2049 grayscale image (L8 ~= 33.5 MiB) slips under the decoder's source-typed
        // alloc cap (128 MiB) and MAX_DECODE_SIDE, but its RGBA8 footprint is ~134 MiB. Before the
        // RGBA budget it would decode and then expand ~4x on to_rgba8(); now it is rejected at
        // decode (avatar RGBA/crop bypassed the decode limit).
        let bytes = gray_png_bytes(MAX_DECODE_SIDE, 2049);
        assert!(matches!(
            decode_image_within_limits(&bytes),
            Err(ImageError::Limits(_))
        ));
    }

    #[test]
    fn rgba_footprint_rejects_grayscale_pixel_bomb_dimensions() {
        // ~11585x11585 grayscale (1 byte/px ~= 128 MiB) slips under the decoder's source-typed
        // alloc cap and MAX_DECODE_SIDE, but expands to ~512 MiB as RGBA — the budget must reject it.
        // Saturating math also rejects absurd dimensions without wrapping.
        assert!(!rgba_footprint_within_budget(11_585, 11_585));
        assert!(!rgba_footprint_within_budget(16_384, 2_049));
        assert!(!rgba_footprint_within_budget(u32::MAX, u32::MAX));
    }

    #[test]
    fn rgba_footprint_accepts_legitimate_media_dimensions() {
        assert!(rgba_footprint_within_budget(2560, 2560)); // largest Telegram photo (~26 MiB RGBA)
        assert!(rgba_footprint_within_budget(100, 100)); // a rendered avatar
        assert!(rgba_footprint_within_budget(1, 1));
    }

    #[test]
    fn image_within_limits_returns_false() {
        let bytes = png_bytes(100, 100);
        assert!(!image_exceeds_telegram_photo_limits(&bytes, None));
    }

    #[test]
    fn image_exceeding_known_file_size_returns_true() {
        let bytes = png_bytes(1, 1);
        assert!(image_exceeds_telegram_photo_limits(
            &bytes,
            Some(11_000_000)
        ));
    }

    #[test]
    fn image_exceeding_side_limit_returns_true() {
        // Telegram downscales (and lossily re-encodes) any photo whose longer side exceeds 2560px,
        // so we degrade such images to a document to preserve the original.
        let bytes = png_bytes(2561, 100);
        assert!(image_exceeds_telegram_photo_limits(&bytes, None));
    }

    #[test]
    fn image_within_side_limit_returns_false() {
        let bytes = png_bytes(2560, 2560);
        assert!(!image_exceeds_telegram_photo_limits(&bytes, None));
    }

    #[test]
    fn image_exceeding_aspect_ratio_returns_true_even_within_side_limit() {
        // The real PHOTO_INVALID_DIMENSIONS gap: both sides <= 2560 but the ratio exceeds 20 (a thin
        // banner / long screenshot). The side cap does NOT catch it; the ratio rule must.
        let bytes = png_bytes(2560, 100); // 25.6:1
        assert!(image_exceeds_telegram_photo_limits(&bytes, None));
        let tall = png_bytes(100, 2200); // 22:1 the other way
        assert!(image_exceeds_telegram_photo_limits(&tall, None));
    }

    #[test]
    fn image_at_or_below_aspect_ratio_returns_false() {
        // "ratio must be at most 20" — exactly 20:1 is accepted, just under is accepted.
        assert!(!image_exceeds_telegram_photo_limits(
            &png_bytes(2560, 128),
            None
        )); // exactly 20:1
        assert!(!image_exceeds_telegram_photo_limits(
            &png_bytes(2000, 120),
            None
        )); // 16.7:1
    }

    #[test]
    fn image_extension_sniffs_format() {
        assert_eq!(image_extension(&png_bytes(8, 8)), "png");
        assert_eq!(image_extension(b"not an image"), "jpg");
    }

    #[test]
    fn non_image_bytes_within_size_limit_returns_false() {
        assert!(!image_exceeds_telegram_photo_limits(
            &[0, 1, 2, 3],
            Some(100)
        ));
    }

    /// A minimal but complete Lottie animation: one red rectangle shape layer over 15 frames at
    /// 30 fps on a 256×256 canvas. rlottie parses and renders this; gzipping it yields a valid `.tgs`.
    const MINIMAL_LOTTIE: &str = r#"{"v":"5.5.2","fr":30,"ip":0,"op":15,"w":256,"h":256,"layers":[{"ty":4,"ind":0,"ip":0,"op":15,"st":0,"sr":1,"bm":0,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[128,128]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]}},"shapes":[{"ty":"gr","it":[{"ty":"rc","d":1,"s":{"a":0,"k":[120,120]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":0}},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100}},{"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},"o":{"a":0,"k":100}}]}]}]}"#;

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn tgs_to_gif_renders_a_minimal_lottie_to_a_looping_gif() {
        let tgs = gzip(MINIMAL_LOTTIE.as_bytes());

        let gif = tgs_to_gif(&tgs, FFMPEG_MAX_OUTPUT_BYTES, 256, 15)
            .await
            .unwrap();

        assert!(
            is_gif(&gif),
            "output should be a GIF, got {:?}",
            &gif[..8.min(gif.len())]
        );
    }

    #[tokio::test]
    async fn image_to_static_gif_renders_a_transparent_gif() {
        // A 2×2 RGBA PNG whose left column is fully transparent.
        let img = image::RgbaImage::from_fn(2, 2, |x, _| {
            if x == 0 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([255, 0, 0, 255])
            }
        });
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();

        let gif = image_to_static_gif(png.into_inner(), FFMPEG_MAX_OUTPUT_BYTES)
            .await
            .unwrap();

        assert!(is_gif(&gif), "output should be a GIF");
    }

    #[tokio::test]
    async fn tgs_to_gif_rejects_a_crafted_frame_count_before_rendering() {
        // Same minimal animation, but the out-point claims ten million frames — the render-frame
        // cap must reject it up front instead of burning a blocking thread for hours.
        let crafted = MINIMAL_LOTTIE.replace("\"op\":15", "\"op\":10000000");
        let tgs = gzip(crafted.as_bytes());

        let error = tgs_to_gif(&tgs, FFMPEG_MAX_OUTPUT_BYTES, 256, 15)
            .await
            .unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("frames"),
            "expected the frame-count cap, got: {message}"
        );
    }

    #[tokio::test]
    async fn tgs_to_gif_rejects_non_gzip_input() {
        let result = tgs_to_gif(
            b"this is not a gzip stream",
            FFMPEG_MAX_OUTPUT_BYTES,
            256,
            15,
        )
        .await;
        assert!(matches!(result, Err(TranscodeError::Tgs(_))));
    }

    #[tokio::test]
    async fn tgs_to_gif_rejects_a_decompression_bomb() {
        // ~64 MiB of one repeated byte compresses tiny but decompresses far past the 16 MiB cap.
        let bomb = gzip(&vec![b'a'; 64 * 1024 * 1024]);
        let result = tgs_to_gif(&bomb, FFMPEG_MAX_OUTPUT_BYTES, 256, 15).await;
        assert!(matches!(
            result,
            Err(TranscodeError::OutputTooLarge(TGS_MAX_DECOMPRESSED_BYTES))
        ));
    }

    #[tokio::test]
    async fn tgs_to_gif_rejects_output_above_the_cap() {
        // A 1-byte output cap makes the very first GIF write overflow the sink.
        let tgs = gzip(MINIMAL_LOTTIE.as_bytes());
        let result = tgs_to_gif(&tgs, 1, 256, 15).await;
        assert!(matches!(result, Err(TranscodeError::OutputTooLarge(_))));
    }
}
