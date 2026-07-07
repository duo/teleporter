//! Measure the static-sticker output the bridge actually produces, by running the REAL pipeline
//! (`services::transcode::transcode_to_sticker_webp_blocking`): downscale to fit the macOS sticker
//! byte ceiling, lossless WebP. Reports input vs output dims/bytes and whether the result clears the
//! macOS `isStaticSticker` ceiling (document must be < 300 KiB = 307_200 bytes, else the macOS
//! native client shows it as a downloadable file instead of a sticker).
//!
//! Usage:
//!   cargo run --release --example measure_sticker -- /path/to/sticker.webp [more.webp ...]

use teleporter::services::transcode;

/// TelegramSwift `TelegramMediaFile.isStaticSticker` requires `size < 300 * 1024`.
const MACOS_STICKER_CEILING: usize = 300 * 1024;

async fn measure(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    let in_dims = transcode::image_dimensions(&bytes);
    let out = transcode::transcode_to_sticker_webp_blocking(bytes.clone()).await?;
    let out_dims = transcode::image_dimensions(&out);

    let kb = |n: usize| n as f64 / 1024.0;
    let dims = |d: Option<(u32, u32)>| d.map_or("?x?".to_string(), |(w, h)| format!("{w}x{h}"));
    println!("--- {path}");
    println!("  input : {}  {:.1} KiB", dims(in_dims), kb(bytes.len()));
    println!(
        "  output: {}  {:.1} KiB ({} bytes)  lossless webp",
        dims(out_dims),
        kb(out.len()),
        out.len()
    );
    println!(
        "  renders as sticker on macOS (< {} bytes): {}",
        MACOS_STICKER_CEILING,
        if out.len() < MACOS_STICKER_CEILING {
            "YES"
        } else {
            "NO"
        }
    );
    Ok(())
}

#[tokio::main]
async fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: cargo run --release --example measure_sticker -- <image-path> [...]");
        std::process::exit(2);
    }
    for path in &paths {
        if let Err(error) = measure(path).await {
            eprintln!("--- {path}\n  ERROR: {error}");
        }
    }
}
