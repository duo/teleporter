//! Classify video files with the bridge's MP4 structural-completeness inspector — the same
//! verdict the QQ-video media gate applies in production. Useful when triaging a "stalled" or
//! "still caching" diagnostic against a file recovered from NapCat's cache
//! (`nt_data/Video/<YYYY-MM>/Ori/<md5>.mp4`).
//!
//! Usage: cargo run --example inspect_mp4 -- <file.mp4> [more files...]

use teleporter::services::mp4::inspect_mp4;

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: inspect_mp4 <file.mp4> [more files...]");
        std::process::exit(2);
    }
    for path in paths {
        match std::fs::read(&path) {
            Ok(bytes) => println!("{path}: {:?} ({} bytes)", inspect_mp4(&bytes), bytes.len()),
            Err(error) => println!("{path}: unreadable: {error}"),
        }
    }
}
