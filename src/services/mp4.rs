//! Structural completeness inspection for ISO-BMFF (MP4) video payloads fetched from OneBot
//! peers.
//!
//! QQ serves a server-transcoded variant of group videos while the message metadata
//! (`file_size`/md5) describes the sender's ORIGINAL upload, so the declared size is not a
//! completeness contract for the bytes NapCat hands over: a complete variant can be smaller
//! (live-verified: "stalled at 87%/96% of declared" videos were byte-perfect playable MP4s) or
//! larger (1.7-2.4x, dozens of deliveries per day) than declared, and a still-downloading
//! partial variant can cross the declared size while broken. Video completeness is therefore
//! judged by container structure: a flat MP4 whose top-level boxes tile exactly to EOF and
//! whose sample tables are fully covered by the present `mdat` payloads is complete regardless
//! of the declared size, while anything recognizably BMFF but not provably complete is treated
//! as still-downloading. Non-BMFF payloads keep the declared-size heuristic.
//!
//! This is deliberately a narrow transfer-truncation proof, not a generic MP4 validator: it
//! answers "did NapCat expose a prefix of a valid cached object?", not "will every decoder
//! accept this file".

use std::time::Duration;

/// Verdict of [`inspect_mp4`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4State {
    /// A non-fragmented MP4 that is provably complete: top-level boxes tile exactly to EOF,
    /// `ftyp` + exactly one `moov` + non-empty `mdat` are present, and every sample-table chunk
    /// extent lies inside a present `mdat` payload. Safe to deliver regardless of declared size.
    CompleteFlat,
    /// Recognizably BMFF but truncation-shaped: a box extends past EOF, trailing bytes are too
    /// short for a box header, `moov`/`mdat` is missing at a clean box boundary (a moov-at-end
    /// file cut before its tables), or a chunk extent points outside the present `mdat` payloads
    /// (a multi-`mdat` file cut after an early `mdat`). Treat as still-downloading.
    IncompleteFlat,
    /// BMFF whose completeness cannot be proven from the bytes alone: fragmented (`moof`/`mvex`
    /// — every complete fragment boundary is an exactly-tiled prefix, so tiling proves nothing),
    /// `size == 0` boxes (a truncated prefix of an extends-to-EOF `mdat` tiles perfectly), or
    /// malformed/unsupported sample tables. Conservatively treated as still-downloading:
    /// delivering a partial video is worse than retrying a complete one.
    AmbiguousBmff,
    /// Not an ISO-BMFF container. The caller keeps its non-structural heuristics.
    NotBmff,
}

/// Classify `bytes` per [`Mp4State`]. Pure byte parsing with checked arithmetic; cost is
/// O(top-level boxes + moov size), independent of `mdat` payload size.
pub fn inspect_mp4(bytes: &[u8]) -> Mp4State {
    // BMFF recognition keys on the ftyp signature at offset 4, the same sniff every mainstream
    // detector uses; 8 bytes (one box header) suffice, so even a barely-started download of a
    // real MP4 is recognized and classified incomplete rather than falling through to the
    // caller's non-structural heuristics. Legacy ftyp-less QuickTime files classify NotBmff and
    // keep the caller's declared-size behavior — safe, just not structurally judged.
    if bytes.len() < 8 || &bytes[4..8] != b"ftyp" {
        return Mp4State::NotBmff;
    }
    classify(bytes)
}

/// Display size and running time of an MP4's first video track: the values Telegram's
/// `DocumentAttributeVideo` needs. Telegram does not probe uploaded videos, so one sent with
/// `w = h = 0` renders in a guessed frame (wrong aspect ratio, often square) and shows a 0:00
/// length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoGeometry {
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
}

/// Read [`VideoGeometry`] from the `moov` of an ISO-BMFF payload.
///
/// Width/height prefer the video track's `tkhd` presentation size (non-square pixels already
/// folded in) turned by its display matrix, so a portrait phone recording stored as 1920x1080
/// plus a 90° matrix reports 1080x1920. A `tkhd` that is missing, zero, or the suspicious 1×1
/// placeholder some muxers write is not trusted as pixels: the same track's sample-entry coded
/// size is used instead, with `pasp` applied only on that fallback (never multiplied on top of
/// a already-presentational `tkhd`). A real square video (both sides > 1) is kept.
///
/// Duration is the `mvhd` movie duration, zero when absent or indeterminate. `None` when the
/// bytes are not BMFF (`ftyp` at offset 4), no `moov` precedes the first unreadable box, or no
/// video track declares a non-zero size. A sized track whose duration cannot be read still
/// returns geometry with `duration = 0`; a duration without a size is dropped — Telegram needs
/// both fields together and 0×0 with a real length still lays out as a square.
///
/// Cost is O(top-level boxes + moov size), independent of `mdat` payload size. Does not change
/// [`inspect_mp4`]'s truncation rules (including rejecting `size == 0` boxes).
pub fn video_geometry(bytes: &[u8]) -> Option<VideoGeometry> {
    if bytes.len() < 8 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let len = bytes.len() as u64;
    let mut off = 0u64;
    let moov = loop {
        let span = read_box(bytes, off, len).ok()?;
        if &span.kind == b"moov" {
            break (span.payload_start, span.end);
        }
        off = span.end;
    };
    let moov_children = children(bytes, moov).ok()?;
    let (width, height) = moov_children
        .iter()
        .filter(|s| &s.kind == b"trak")
        .find_map(|s| video_track_size(bytes, (s.payload_start, s.end)))?;
    let duration = find_child(&moov_children, b"mvhd")
        .and_then(|mvhd| movie_duration(bytes, mvhd))
        .unwrap_or_default();
    Some(VideoGeometry {
        width,
        height,
        duration,
    })
}

struct TkhdSize {
    width: u32,
    height: u32,
    quarter_turn: bool,
}

/// Presentation size of `trak` when it is a video track (`hdlr` = `vide`).
fn video_track_size(bytes: &[u8], trak: (u64, u64)) -> Option<(u32, u32)> {
    let trak_children = children(bytes, trak).ok()?;
    let mdia = find_child(&trak_children, b"mdia")?;
    // hdlr: version/flags (4) + pre_defined (4) + handler_type (4).
    let (hdlr, hdlr_end) = find_child(&children(bytes, mdia).ok()?, b"hdlr")?;
    if hdlr + 12 > hdlr_end || read_u32(bytes, hdlr + 8)? != u32::from_be_bytes(*b"vide") {
        return None;
    }
    let tkhd = find_child(&trak_children, b"tkhd").and_then(|span| parse_tkhd(bytes, span));
    let sample = video_sample_size(bytes, mdia);
    let (mut width, mut height) =
        pick_presentation_size(tkhd.as_ref().map(|t| (t.width, t.height)), sample)?;
    if tkhd.is_some_and(|t| t.quarter_turn) {
        std::mem::swap(&mut width, &mut height);
    }
    Some((width, height))
}

fn parse_tkhd(bytes: &[u8], (tkhd, tkhd_end): (u64, u64)) -> Option<TkhdSize> {
    // tkhd: version/flags (4), times + track id + duration (20 bytes in v0, 32 in v1),
    // reserved/layer/group/volume (16), the 3x3 display matrix (36), then 16.16 width and height.
    let fields = match *bytes.get(usize::try_from(tkhd).ok()?)? {
        0 => 20,
        1 => 32,
        _ => return None,
    };
    let matrix = tkhd + 4 + fields + 16;
    let size = matrix + 36;
    if size + 8 > tkhd_end {
        return None;
    }
    let width = read_u32(bytes, size)? >> 16;
    let height = read_u32(bytes, size + 4)? >> 16;
    // Matrix order is {a, b, u, c, d, v, x, y, w}: a quarter turn zeroes the a/d diagonal AND
    // has a non-zero off-diagonal (b or c). An all-zero matrix is not a rotation.
    let a = read_u32(bytes, matrix)?;
    let b = read_u32(bytes, matrix + 4)?;
    let c = read_u32(bytes, matrix + 12)?;
    let d = read_u32(bytes, matrix + 16)?;
    let quarter_turn = a == 0 && d == 0 && (b != 0 || c != 0);
    Some(TkhdSize {
        width,
        height,
        quarter_turn,
    })
}

/// Coded size of the first sample entry, with `pasp` folded in when present. `None` when the
/// stbl chain is absent or the entry has no positive size after PASP.
fn video_sample_size(bytes: &[u8], mdia: (u64, u64)) -> Option<(u32, u32)> {
    let minf = find_child(&children(bytes, mdia).ok()?, b"minf")?;
    let stbl = find_child(&children(bytes, minf).ok()?, b"stbl")?;
    let (stsd, stsd_end) = find_child(&children(bytes, stbl).ok()?, b"stsd")?;
    // stsd: version/flags (4) + entry_count (4) + sample entries as boxes.
    if stsd + 8 > stsd_end {
        return None;
    }
    if read_u32(bytes, stsd + 4)? == 0 {
        return None;
    }
    let entry = children(bytes, (stsd + 8, stsd_end))
        .ok()?
        .into_iter()
        .next()?;
    // VisualSampleEntry's fixed header is 78 bytes; width/height sit at +24, pasp follows the header.
    if entry.payload_start + 78 > entry.end {
        return None;
    }
    let width = u32::from(read_u16(bytes, entry.payload_start + 24)?);
    let height = u32::from(read_u16(bytes, entry.payload_start + 26)?);
    // VisualSampleEntry's fixed header is 78 bytes; pasp/clap/avcC follow it.
    let pasp = if entry.payload_start + 78 <= entry.end {
        find_child(
            &children(bytes, (entry.payload_start + 78, entry.end)).ok()?,
            b"pasp",
        )
        .and_then(|(start, end)| {
            if start + 8 > end {
                None
            } else {
                Some((read_u32(bytes, start)?, read_u32(bytes, start + 4)?))
            }
        })
    } else {
        None
    };
    apply_pasp(width, height, pasp)
}

fn apply_pasp(width: u32, height: u32, pasp: Option<(u32, u32)>) -> Option<(u32, u32)> {
    let Some((h_spacing, v_spacing)) = pasp else {
        return (width > 0 && height > 0).then_some((width, height));
    };
    if h_spacing == 0 || v_spacing == 0 || h_spacing == v_spacing {
        return (width > 0 && height > 0).then_some((width, height));
    }
    let width = u32::try_from(
        u64::from(width)
            .checked_mul(u64::from(h_spacing))?
            .checked_div(u64::from(v_spacing))?,
    )
    .ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Prefer a real `tkhd` presentation size. 1×1 (and 0) is treated as a muxer placeholder, not as
/// a 1-pixel video: fall back to the sample-entry size. A genuine square (both sides > 1) is
/// kept. Collapsing leftover 1×1 to 0×0 is not a Telegram-layout fix — the client still guesses
/// a square frame — so a tiny declared size is preserved only when no better sample size exists.
fn pick_presentation_size(
    tkhd: Option<(u32, u32)>,
    sample: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if let Some(size) = tkhd.filter(|(w, h)| *w > 1 && *h > 1) {
        return Some(size);
    }
    if let Some(size) = sample.filter(|(w, h)| *w > 1 && *h > 1) {
        return Some(size);
    }
    tkhd.filter(|(w, h)| *w > 0 && *h > 0)
        .or_else(|| sample.filter(|(w, h)| *w > 0 && *h > 0))
}

/// `mvhd` duration over its timescale; `None` when malformed or indeterminate (all ones).
fn movie_duration(bytes: &[u8], (start, end): (u64, u64)) -> Option<Duration> {
    // version/flags (4), creation + modification times (4 or 8 each), timescale (4), duration
    // (4 or 8).
    let (timescale, units) = match *bytes.get(usize::try_from(start).ok()?)? {
        0 if start + 20 <= end => {
            let units = read_u32(bytes, start + 16)?;
            (
                read_u32(bytes, start + 12)?,
                (units != u32::MAX).then_some(u64::from(units))?,
            )
        }
        1 if start + 32 <= end => {
            let units = read_u64(bytes, start + 24)?;
            (
                read_u32(bytes, start + 20)?,
                (units != u64::MAX).then_some(units)?,
            )
        }
        _ => return None,
    };
    if timescale == 0 {
        return None;
    }
    let timescale = u64::from(timescale);
    // The remainder is below the u32 timescale, so remainder * 1e9 stays far inside u64.
    let nanos = (units % timescale) * 1_000_000_000 / timescale;
    Some(Duration::new(units / timescale, u32::try_from(nanos).ok()?))
}

/// A parsed box header: payload range within the file and the end offset of the whole box.
struct BoxSpan {
    kind: [u8; 4],
    payload_start: u64,
    end: u64,
}

enum BoxErr {
    /// Not enough bytes for the header, or the declared size runs past EOF: truncation-shaped.
    Truncated,
    /// `size == 0` ("extends to EOF"): any truncated prefix tiles perfectly, so unprovable.
    ToEof,
    /// Internally inconsistent header (size below the header's own length, overflow).
    Malformed,
}

/// Read one box header at `off` within `bytes[..limit]`.
fn read_box(bytes: &[u8], off: u64, limit: u64) -> Result<BoxSpan, BoxErr> {
    if limit - off < 8 {
        return Err(BoxErr::Truncated);
    }
    let at = off as usize;
    let size32 = u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    let kind: [u8; 4] = bytes[at + 4..at + 8].try_into().expect("4 bytes");
    let (total, mut header) = if size32 == 0 {
        return Err(BoxErr::ToEof);
    } else if size32 == 1 {
        if limit - off < 16 {
            return Err(BoxErr::Truncated);
        }
        let large = u64::from_be_bytes(bytes[at + 8..at + 16].try_into().expect("8 bytes"));
        if large < 16 {
            return Err(BoxErr::Malformed);
        }
        (large, 16u64)
    } else {
        if size32 < 8 {
            return Err(BoxErr::Malformed);
        }
        (u64::from(size32), 8u64)
    };
    // A `uuid` box carries a 16-byte user type after the size/kind header.
    if &kind == b"uuid" {
        header += 16;
        if total < header {
            return Err(BoxErr::Malformed);
        }
    }
    let end = off.checked_add(total).ok_or(BoxErr::Malformed)?;
    if end > limit {
        return Err(BoxErr::Truncated);
    }
    Ok(BoxSpan {
        kind,
        payload_start: off + header,
        end,
    })
}

fn classify(bytes: &[u8]) -> Mp4State {
    let len = bytes.len() as u64;
    let mut off = 0u64;
    let mut moov: Option<(u64, u64)> = None;
    let mut moov_count = 0usize;
    let mut mdats: Vec<(u64, u64)> = Vec::new();
    while off < len {
        let span = match read_box(bytes, off, len) {
            Ok(span) => span,
            Err(BoxErr::Truncated) => return Mp4State::IncompleteFlat,
            Err(BoxErr::ToEof) | Err(BoxErr::Malformed) => return Mp4State::AmbiguousBmff,
        };
        match &span.kind {
            b"moof" => return Mp4State::AmbiguousBmff,
            b"moov" => {
                moov_count += 1;
                moov = Some((span.payload_start, span.end));
            }
            b"mdat" => {
                // Same amplification bound as `children`: a crafted file of millions of tiny
                // mdat boxes must not materialize a giant Vec on the polling task.
                if mdats.len() >= MAX_CONTAINER_CHILDREN {
                    return Mp4State::AmbiguousBmff;
                }
                mdats.push((span.payload_start, span.end));
            }
            _ => {}
        }
        off = span.end;
    }
    // The loop exits only at off == len: top-level boxes tile exactly to EOF.
    let Some(moov) = moov else {
        // Clean tiling but no moov yet — the moov-at-end shape of a partial download.
        return Mp4State::IncompleteFlat;
    };
    if moov_count > 1 {
        return Mp4State::AmbiguousBmff;
    }
    if !mdats.iter().any(|(start, end)| end > start) {
        return Mp4State::IncompleteFlat;
    }
    validate_sample_coverage(bytes, moov, &mdats)
}

/// A real-world container box holds a handful of children (a moov: some traks plus metadata).
/// Beyond this count the payload is a crafted amplification, not a video: a cap-sized buffer of
/// 8-byte boxes would otherwise materialize millions of `BoxSpan`s (hundreds of MiB) SYNCHRONOUSLY
/// on the polling task. The same bound caps the top-level `mdat` list in [`classify`].
const MAX_CONTAINER_CHILDREN: usize = 1024;

/// Iterate the direct children of a container box payload. Any malformed/truncated child inside
/// a container whose own extent was already verified means a corrupt (not truncation-shaped)
/// file, so callers map errors to [`Mp4State::AmbiguousBmff`].
fn children(bytes: &[u8], range: (u64, u64)) -> Result<Vec<BoxSpan>, ()> {
    let (mut off, limit) = range;
    let mut out = Vec::new();
    while off < limit {
        if out.len() >= MAX_CONTAINER_CHILDREN {
            return Err(());
        }
        let span = read_box(bytes, off, limit).map_err(|_| ())?;
        off = span.end;
        out.push(span);
    }
    Ok(out)
}

fn find_child(spans: &[BoxSpan], kind: &[u8; 4]) -> Option<(u64, u64)> {
    spans
        .iter()
        .find(|s| &s.kind == kind)
        .map(|s| (s.payload_start, s.end))
}

/// Verify that every chunk's full byte extent (chunk offset + the sizes of all samples the
/// `stsc` run assigns to it) lies wholly inside a present `mdat` payload. Chunk offsets alone
/// are not enough: a chunk holds multiple variable-sized samples, so a file cut inside the last
/// chunk still has an in-range `stco` entry.
fn validate_sample_coverage(bytes: &[u8], moov: (u64, u64), mdats: &[(u64, u64)]) -> Mp4State {
    let Ok(moov_children) = children(bytes, moov) else {
        return Mp4State::AmbiguousBmff;
    };
    // mvex inside moov declares movie fragments: same unprovability as a top-level moof.
    if find_child(&moov_children, b"mvex").is_some() {
        return Mp4State::AmbiguousBmff;
    }
    let traks: Vec<(u64, u64)> = moov_children
        .iter()
        .filter(|s| &s.kind == b"trak")
        .map(|s| (s.payload_start, s.end))
        .collect();
    if traks.is_empty() {
        return Mp4State::AmbiguousBmff;
    }
    // At least one track must actually prove sample coverage: a file whose every track is
    // sample-less has certified nothing about its mdat bytes (an initialized-but-unpopulated
    // or doctored moov must not deliver).
    let mut any_covered = false;
    for trak in traks {
        match validate_trak(bytes, trak, mdats) {
            (Mp4State::CompleteFlat, covered) => any_covered |= covered,
            (other, _) => return other,
        }
    }
    if !any_covered {
        return Mp4State::AmbiguousBmff;
    }
    Mp4State::CompleteFlat
}

/// Returns the trak verdict plus whether the trak actually PROVED coverage of at least one
/// chunk extent (an empty helper track is acceptable but certifies nothing).
fn validate_trak(bytes: &[u8], trak: (u64, u64), mdats: &[(u64, u64)]) -> (Mp4State, bool) {
    let stbl = (|| {
        let mdia = find_child(&children(bytes, trak).ok()?, b"mdia")?;
        let minf = find_child(&children(bytes, mdia).ok()?, b"minf")?;
        let stbl = find_child(&children(bytes, minf).ok()?, b"stbl")?;
        children(bytes, stbl).ok()
    })();
    let Some(stbl) = stbl else {
        return (Mp4State::AmbiguousBmff, false);
    };

    if find_child(&stbl, b"stz2").is_some() {
        // stz2 (compact 4/8/16-bit sample sizes) is absent from the QQ/WeChat corpus; parsing it
        // buys nothing today. Ambiguous keeps the safe still-downloading treatment.
        return (Mp4State::AmbiguousBmff, false);
    }

    // Chunk offsets: exactly one of stco (32-bit) / co64 (64-bit).
    let offsets = match (find_child(&stbl, b"stco"), find_child(&stbl, b"co64")) {
        (Some(_), Some(_)) | (None, None) => return (Mp4State::AmbiguousBmff, false),
        (Some(stco), None) => read_offset_table(bytes, stco, 4),
        (None, Some(co64)) => read_offset_table(bytes, co64, 8),
    };
    let Some(offsets) = offsets else {
        return (Mp4State::AmbiguousBmff, false);
    };
    if offsets.count == 0 {
        // A sample-less track (empty stco) references no data — but only if its size table
        // agrees: an stsz DECLARING samples while no chunk exists to hold them is malformed,
        // and certifying it would let a doctored moov bypass the coverage proof entirely.
        // Only an explicitly parsed zero-sample stsz qualifies as an empty helper track — a
        // MISSING or malformed stsz is spec-violating and gets the conservative treatment.
        return match find_child(&stbl, b"stsz").and_then(|range| read_stsz(bytes, range)) {
            Some(sizes) if sizes.count() == 0 => (Mp4State::CompleteFlat, false),
            _ => (Mp4State::AmbiguousBmff, false),
        };
    }

    let Some(stsc) = find_child(&stbl, b"stsc").and_then(|r| read_stsc(bytes, r)) else {
        return (Mp4State::AmbiguousBmff, false);
    };
    let Some(sizes) = find_child(&stbl, b"stsz").and_then(|r| read_stsz(bytes, r)) else {
        return (Mp4State::AmbiguousBmff, false);
    };
    if stsc.is_empty() {
        return (Mp4State::AmbiguousBmff, false);
    }

    let total_samples = sizes.count();
    let mut consumed = 0u64;
    let mut run = 0usize;
    // Coverage counts only when at least one chunk extent has POSITIVE length: a doctored
    // all-zero-size sample table would otherwise "cover" mdat with zero bytes and certify a
    // file whose media data was never actually proven present.
    let mut covered = false;
    for i in 0..offsets.count {
        let Some(chunk_start) = offsets.get(i) else {
            return (Mp4State::AmbiguousBmff, false);
        };
        let chunk_no = u32::try_from(i + 1).unwrap_or(u32::MAX); // stsc numbers chunks from 1
        while run + 1 < stsc.len() && stsc[run + 1].0 <= chunk_no {
            run += 1;
        }
        let per_chunk = u64::from(stsc[run].1);
        if per_chunk == 0
            || consumed
                .checked_add(per_chunk)
                .is_none_or(|c| c > total_samples)
        {
            return (Mp4State::AmbiguousBmff, false);
        }
        let Some(chunk_bytes) = sizes.span(consumed, per_chunk) else {
            return (Mp4State::AmbiguousBmff, false);
        };
        consumed += per_chunk;
        let Some(chunk_end) = chunk_start.checked_add(chunk_bytes) else {
            return (Mp4State::AmbiguousBmff, false);
        };
        // The extent must sit wholly inside ONE mdat payload (chunks are contiguous byte runs).
        // `mdats` is in file order (top-level boxes tile), so binary-search the last payload
        // starting at or before the chunk — a linear rescan per chunk would let a crafted
        // many-mdat/many-chunk file force quadratic work on the polling task.
        let candidate = mdats.partition_point(|(start, _)| *start <= chunk_start);
        if candidate == 0 || chunk_end > mdats[candidate - 1].1 {
            return (Mp4State::IncompleteFlat, false);
        }
        covered |= chunk_bytes > 0;
    }
    if consumed != total_samples {
        return (Mp4State::AmbiguousBmff, false);
    }
    (Mp4State::CompleteFlat, covered)
}

fn read_u16(bytes: &[u8], at: u64) -> Option<u16> {
    let at = usize::try_from(at).ok()?;
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(bytes: &[u8], at: u64) -> Option<u32> {
    let at = usize::try_from(at).ok()?;
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], at: u64) -> Option<u64> {
    let at = usize::try_from(at).ok()?;
    Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// A validated chunk-offset table (stco/co64) read lazily: entries are decoded on demand
/// instead of widened into a `Vec<u64>` — a near-cap stco would otherwise materialize a second
/// payload-sized allocation on the polling task while the media body stays resident.
struct ChunkOffsets<'a> {
    bytes: &'a [u8],
    table: u64,
    count: u64,
    width: u64,
}

impl ChunkOffsets<'_> {
    fn get(&self, i: u64) -> Option<u64> {
        let at = self.table.checked_add(i.checked_mul(self.width)?)?;
        if self.width == 4 {
            read_u32(self.bytes, at).map(u64::from)
        } else {
            read_u64(self.bytes, at)
        }
    }
}

/// Validate a full-box (version/flags + entry_count) table of `width`-byte chunk offsets,
/// checking the entry count against the box's own extent up front.
fn read_offset_table(bytes: &[u8], range: (u64, u64), width: u64) -> Option<ChunkOffsets<'_>> {
    let (payload, end) = range;
    // The fixed fields must fit inside the box itself: read_u32 is bounded only by the FILE, so
    // an undersized box would otherwise read its fields out of the next sibling's bytes.
    if payload.checked_add(8)? > end {
        return None;
    }
    let count = u64::from(read_u32(bytes, payload.checked_add(4)?)?);
    let table = payload.checked_add(8)?;
    if count.checked_mul(width)?.checked_add(table)? > end {
        return None;
    }
    Some(ChunkOffsets {
        bytes,
        table,
        count,
        width,
    })
}

/// stsc is run-length encoded, so real-world tables hold a handful of runs (a pathological
/// one-run-per-chunk muxer on an hours-long video stays in the low hundreds of thousands);
/// beyond this bound the table is an allocation-amplification payload, not a video. Unlike the
/// lazily-read chunk offsets, runs need materializing for the lookahead walk, hence a cap.
const MAX_STSC_ENTRIES: u64 = 65_536;

/// stsc entries as (first_chunk, samples_per_chunk); runs must start at chunk 1 and be strictly
/// increasing for the run arithmetic in [`validate_trak`] to hold.
fn read_stsc(bytes: &[u8], range: (u64, u64)) -> Option<Vec<(u32, u32)>> {
    let (payload, end) = range;
    // See read_offset_table: fixed fields must fit inside the box, not just the file.
    if payload.checked_add(8)? > end {
        return None;
    }
    let count = u64::from(read_u32(bytes, payload.checked_add(4)?)?);
    if count > MAX_STSC_ENTRIES {
        return None;
    }
    let table = payload.checked_add(8)?;
    if count.checked_mul(12)?.checked_add(table)? > end {
        return None;
    }
    let mut out = Vec::with_capacity(usize::try_from(count).ok()?);
    for i in 0..count {
        let at = table + i * 12;
        let first_chunk = read_u32(bytes, at)?;
        let per_chunk = read_u32(bytes, at + 4)?;
        if (i == 0 && first_chunk != 1) || out.last().is_some_and(|(prev, _)| *prev >= first_chunk)
        {
            return None;
        }
        out.push((first_chunk, per_chunk));
    }
    Some(out)
}

/// Sample sizes: either one constant size for `count` samples or a per-sample u32 table.
enum SampleSizes<'a> {
    Constant {
        size: u32,
        count: u32,
    },
    Table {
        bytes: &'a [u8],
        table: u64,
        count: u32,
    },
}

impl SampleSizes<'_> {
    fn count(&self) -> u64 {
        u64::from(match self {
            SampleSizes::Constant { count, .. } | SampleSizes::Table { count, .. } => *count,
        })
    }

    /// Total bytes of `n` consecutive samples starting at sample index `from`.
    fn span(&self, from: u64, n: u64) -> Option<u64> {
        match self {
            SampleSizes::Constant { size, .. } => n.checked_mul(u64::from(*size)),
            SampleSizes::Table { bytes, table, .. } => {
                let mut total = 0u64;
                for i in from..from.checked_add(n)? {
                    total = total.checked_add(u64::from(read_u32(
                        bytes,
                        table.checked_add(i.checked_mul(4)?)?,
                    )?))?;
                }
                Some(total)
            }
        }
    }
}

fn read_stsz(bytes: &[u8], range: (u64, u64)) -> Option<SampleSizes<'_>> {
    let (payload, end) = range;
    // See read_offset_table: the fixed fields (version/flags + sample_size + sample_count) must
    // fit inside the box, not just the file — an undersized stsz would otherwise read size and
    // count out of the next sibling's bytes and could certify malformed media.
    if payload.checked_add(12)? > end {
        return None;
    }
    let size = read_u32(bytes, payload.checked_add(4)?)?;
    let count = read_u32(bytes, payload.checked_add(8)?)?;
    if size != 0 {
        return Some(SampleSizes::Constant { size, count });
    }
    let table = payload.checked_add(12)?;
    if u64::from(count).checked_mul(4)?.checked_add(table)? > end {
        return None;
    }
    Some(SampleSizes::Table {
        bytes,
        table,
        count,
    })
}

/// Test fixture builders, shared with the enrich retry-loop tests.
#[cfg(test)]
pub(crate) mod fixtures {
    /// A box with a 32-bit size header.
    pub(crate) fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(payload);
        v
    }

    /// A box with a 64-bit largesize header (`size == 1`).
    pub(crate) fn bx_large(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = 1u32.to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(&(payload.len() as u64 + 16).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    pub(crate) fn ftyp() -> Vec<u8> {
        bx(b"ftyp", b"isom\x00\x00\x02\x00")
    }

    pub(crate) fn full_box(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 4]; // version 0, flags 0
        v.extend_from_slice(payload);
        v
    }

    pub(crate) fn stsc(entries: &[(u32, u32)]) -> Vec<u8> {
        let mut p = (entries.len() as u32).to_be_bytes().to_vec();
        for (first_chunk, per_chunk) in entries {
            p.extend_from_slice(&first_chunk.to_be_bytes());
            p.extend_from_slice(&per_chunk.to_be_bytes());
            p.extend_from_slice(&1u32.to_be_bytes()); // sample description index
        }
        bx(b"stsc", &full_box(&p))
    }

    pub(crate) fn stco(offsets: &[u32]) -> Vec<u8> {
        let mut p = (offsets.len() as u32).to_be_bytes().to_vec();
        for o in offsets {
            p.extend_from_slice(&o.to_be_bytes());
        }
        bx(b"stco", &full_box(&p))
    }

    pub(crate) fn stsz_table(sizes: &[u32]) -> Vec<u8> {
        let mut p = 0u32.to_be_bytes().to_vec(); // sample_size 0 => per-sample table
        p.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
        for s in sizes {
            p.extend_from_slice(&s.to_be_bytes());
        }
        bx(b"stsz", &full_box(&p))
    }

    /// stsz with a CONSTANT sample size (`sample_size != 0`, no per-sample table).
    pub(crate) fn stsz_const(size: u32, count: u32) -> Vec<u8> {
        let mut p = size.to_be_bytes().to_vec();
        p.extend_from_slice(&count.to_be_bytes());
        bx(b"stsz", &full_box(&p))
    }

    /// 64-bit chunk offsets (co64); offsets widened from u32 for fixture convenience.
    pub(crate) fn co64(offsets: &[u32]) -> Vec<u8> {
        let mut p = (offsets.len() as u32).to_be_bytes().to_vec();
        for o in offsets {
            p.extend_from_slice(&u64::from(*o).to_be_bytes());
        }
        bx(b"co64", &full_box(&p))
    }

    pub(crate) fn moov_with_stbl(stbl_children: Vec<Vec<u8>>) -> Vec<u8> {
        moov_with(&[], stbl_children)
    }

    /// A moov holding `extra_children` (e.g. an `mvex`) alongside one trak>mdia>minf>stbl chain.
    pub(crate) fn moov_with(extra_children: &[u8], stbl_children: Vec<Vec<u8>>) -> Vec<u8> {
        let stbl = bx(b"stbl", &stbl_children.concat());
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &minf);
        let trak = bx(b"trak", &mdia);
        bx(b"moov", &[extra_children.to_vec(), trak].concat())
    }

    /// Two-pass assembly of `ftyp + moov + mdat`: `build_moov` is called once with dummy chunk
    /// offsets to fix the layout, then with the real offsets of chunks laid consecutively into
    /// the mdat payload (`chunk_bytes` per chunk, `mdat_len` total payload).
    pub(crate) fn assemble_flat(
        build_moov: impl Fn(&[u32]) -> Vec<u8>,
        chunk_bytes: &[u32],
        mdat_len: usize,
    ) -> Vec<u8> {
        let dummy = build_moov(&vec![0u32; chunk_bytes.len()]);
        let mut at = (ftyp().len() + dummy.len() + 8) as u32;
        let mut offsets = Vec::with_capacity(chunk_bytes.len());
        for chunk in chunk_bytes {
            offsets.push(at);
            at += chunk;
        }
        let moov = build_moov(&offsets);
        assert_eq!(
            moov.len(),
            dummy.len(),
            "offset width must not change the layout"
        );
        [ftyp(), moov, bx(b"mdat", &vec![0xAB; mdat_len])].concat()
    }

    /// A complete flat MP4: one track, `sample_sizes` split into chunks of `per_chunk` samples,
    /// a single `mdat` holding exactly the referenced bytes. Layout: ftyp + moov + mdat.
    pub(crate) fn flat_mp4(sample_sizes: &[u32], per_chunk: u32) -> Vec<u8> {
        let chunk_count = sample_sizes.len().div_ceil(per_chunk as usize);
        // stco length depends only on the entry COUNT, so a dummy pass fixes the layout.
        let dummy = moov_with_stbl(vec![
            stsc(&[(1, per_chunk)]),
            stsz_table(sample_sizes),
            stco(&vec![0u32; chunk_count]),
        ]);
        let mdat_payload_start = (ftyp().len() + dummy.len() + 8) as u32;
        let mut offsets = Vec::with_capacity(chunk_count);
        let mut at = mdat_payload_start;
        for chunk in sample_sizes.chunks(per_chunk as usize) {
            offsets.push(at);
            at += chunk.iter().sum::<u32>();
        }
        let moov = moov_with_stbl(vec![
            stsc(&[(1, per_chunk)]),
            stsz_table(sample_sizes),
            stco(&offsets),
        ]);
        let mdat_len = sample_sizes.iter().sum::<u32>() as usize;
        [ftyp(), moov, bx(b"mdat", &vec![0xAB; mdat_len])].concat()
    }

    pub(crate) const IDENTITY: [i32; 4] = [0x1_0000, 0, 0, 0x1_0000];
    pub(crate) const QUARTER_TURN: [i32; 4] = [0, 0x1_0000, -0x1_0000, 0];
    pub(crate) const ZERO_MATRIX: [i32; 4] = [0, 0, 0, 0];

    fn full_box_ver(version: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![version, 0, 0, 0];
        v.extend_from_slice(payload);
        v
    }

    /// Version-0/1 `tkhd` with display matrix `[a, b, c, d]` (16.16) and an integer size.
    pub(crate) fn tkhd(version: u8, matrix: [i32; 4], width: u32, height: u32) -> Vec<u8> {
        let fields = if version == 1 { 32 } else { 20 };
        let mut p = vec![0u8; fields + 16];
        let [a, b, c, d] = matrix;
        for m in [a, b, 0, c, d, 0, 0, 0, 0x4000_0000] {
            p.extend_from_slice(&m.to_be_bytes());
        }
        p.extend_from_slice(&(width << 16).to_be_bytes());
        p.extend_from_slice(&(height << 16).to_be_bytes());
        bx(b"tkhd", &full_box_ver(version, &p))
    }

    pub(crate) fn mvhd(version: u8, timescale: u32, units: u64) -> Vec<u8> {
        let mut p = vec![0u8; if version == 1 { 16 } else { 8 }];
        p.extend_from_slice(&timescale.to_be_bytes());
        if version == 1 {
            p.extend_from_slice(&units.to_be_bytes());
        } else {
            p.extend_from_slice(&(units as u32).to_be_bytes());
        }
        p.extend_from_slice(&[0u8; 80]);
        bx(b"mvhd", &full_box_ver(version, &p))
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 4];
        p.extend_from_slice(handler);
        p.extend_from_slice(&[0u8; 13]);
        bx(b"hdlr", &full_box(&p))
    }

    pub(crate) fn avc1(width: u16, height: u16, pasp: Option<(u32, u32)>) -> Vec<u8> {
        let mut p = vec![0u8; 6];
        p.extend_from_slice(&1u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 16]);
        p.extend_from_slice(&width.to_be_bytes());
        p.extend_from_slice(&height.to_be_bytes());
        p.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        p.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&1u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 32]);
        p.extend_from_slice(&0x0018u16.to_be_bytes());
        p.extend_from_slice(&(-1i16).to_be_bytes());
        if let Some((h_spacing, v_spacing)) = pasp {
            let mut pasp_payload = h_spacing.to_be_bytes().to_vec();
            pasp_payload.extend_from_slice(&v_spacing.to_be_bytes());
            p.extend_from_slice(&bx(b"pasp", &pasp_payload));
        }
        bx(b"avc1", &p)
    }

    pub(crate) fn stsd_visual(width: u16, height: u16, pasp: Option<(u32, u32)>) -> Vec<u8> {
        let mut p = 1u32.to_be_bytes().to_vec();
        p.extend_from_slice(&avc1(width, height, pasp));
        bx(b"stsd", &full_box(&p))
    }

    pub(crate) fn vide_trak(tkhd: Vec<u8>, stsd: Option<Vec<u8>>) -> Vec<u8> {
        let minf = stsd
            .map(|stsd| bx(b"minf", &bx(b"stbl", &stsd)))
            .unwrap_or_default();
        let mut mdia_payload = hdlr(b"vide");
        mdia_payload.extend(minf);
        bx(b"trak", &[tkhd, bx(b"mdia", &mdia_payload)].concat())
    }

    pub(crate) fn soun_trak(tkhd: Vec<u8>) -> Vec<u8> {
        bx(b"trak", &[tkhd, bx(b"mdia", &hdlr(b"soun"))].concat())
    }

    /// A complete-enough MP4 for geometry tests and the sender attribute seam: ftyp + moov + mdat.
    pub(crate) fn video_geometry_file(
        width: u32,
        height: u32,
        timescale: u32,
        units: u32,
    ) -> Vec<u8> {
        let moov = bx(
            b"moov",
            &[
                mvhd(0, timescale, u64::from(units)),
                vide_trak(tkhd(0, IDENTITY, width, height), None),
            ]
            .concat(),
        );
        [ftyp(), moov, bx(b"mdat", &[0xAB; 16])].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{
        IDENTITY, QUARTER_TURN, ZERO_MATRIX, assemble_flat, avc1, bx, bx_large, co64, flat_mp4,
        ftyp, full_box, moov_with, moov_with_stbl, mvhd, soun_trak, stco, stsc, stsd_visual,
        stsz_const, stsz_table, tkhd, vide_trak, video_geometry_file,
    };
    use super::{Mp4State, VideoGeometry, inspect_mp4, video_geometry};
    use std::time::Duration;

    #[test]
    fn complete_flat_mp4_is_complete() {
        assert_eq!(
            inspect_mp4(&flat_mp4(&[10, 20, 30, 40], 2)),
            Mp4State::CompleteFlat
        );
    }

    #[test]
    fn non_bmff_bytes_are_not_bmff() {
        assert_eq!(inspect_mp4(b"hello world, not a video"), Mp4State::NotBmff);
        assert_eq!(inspect_mp4(b""), Mp4State::NotBmff);
        assert_eq!(inspect_mp4(&[0u8; 11]), Mp4State::NotBmff);
    }

    #[test]
    fn barely_started_ftyp_prefix_is_incomplete() {
        // One box header is enough to recognize BMFF: an 8-11-byte prefix of a real download
        // must classify incomplete (and keep retrying), not NotBmff (which would fall through
        // to declared-size heuristics that vanish when file_size is absent).
        let full = flat_mp4(&[10, 20], 2);
        for cut in 8..12 {
            assert_eq!(
                inspect_mp4(&full[..cut]),
                Mp4State::IncompleteFlat,
                "cut {cut}"
            );
        }
    }

    #[test]
    fn truncated_tail_is_incomplete() {
        // Cutting anywhere inside the trailing mdat leaves its box header declaring more bytes
        // than the file holds.
        let full = flat_mp4(&[10, 20, 30, 40], 2);
        for cut in [1, 17, 50] {
            assert_eq!(
                inspect_mp4(&full[..full.len() - cut]),
                Mp4State::IncompleteFlat,
                "cut {cut}"
            );
        }
    }

    #[test]
    fn moov_at_end_complete_passes_and_partial_fails() {
        // Rebuild the flat fixture as ftyp + mdat + moov (non-faststart).
        let sizes = [10u32, 20, 30, 40];
        let mdat_payload_start = (ftyp().len() + 8) as u32;
        let moov = moov_with_stbl(vec![
            stsc(&[(1, 2)]),
            stsz_table(&sizes),
            stco(&[mdat_payload_start, mdat_payload_start + 30]),
        ]);
        let full = [ftyp(), bx(b"mdat", &[0xCD; 100]), moov].concat();
        assert_eq!(inspect_mp4(&full), Mp4State::CompleteFlat);
        // A download cut anywhere before the end of moov: either mid-mdat (truncated box) or
        // after mdat but before/inside moov (missing/truncated moov). All must read incomplete.
        let mdat_end = ftyp().len() + 8 + 100;
        for cut in [mdat_end - 20, mdat_end, mdat_end + 10] {
            assert_eq!(
                inspect_mp4(&full[..cut]),
                Mp4State::IncompleteFlat,
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn fragmented_mp4_is_ambiguous() {
        let fragmented = [ftyp(), bx(b"moof", &[0u8; 16]), bx(b"mdat", &[0u8; 8])].concat();
        assert_eq!(inspect_mp4(&fragmented), Mp4State::AmbiguousBmff);
        // mvex inside moov declares fragments even when no moof has arrived yet. The fixture is
        // OTHERWISE COMPLETE (valid tables covering the mdat) so that only the mvex guard can
        // reject it — an empty-stbl fixture would trip the missing-stco path instead and let the
        // guard rot.
        let build = |extra: &[u8]| {
            assemble_flat(
                |offs| {
                    moov_with(
                        extra,
                        vec![stsc(&[(1, 2)]), stsz_table(&[10, 20]), stco(offs)],
                    )
                },
                &[30],
                30,
            )
        };
        // Sanity: the identical file without mvex is complete.
        assert_eq!(inspect_mp4(&build(&[])), Mp4State::CompleteFlat);
        assert_eq!(
            inspect_mp4(&build(&bx(b"mvex", &[]))),
            Mp4State::AmbiguousBmff
        );
    }

    #[test]
    fn size_zero_box_is_ambiguous() {
        // size == 0 means "extends to EOF": any truncated prefix tiles perfectly, so the walk
        // must refuse to certify it.
        let mut mdat_to_eof = 0u32.to_be_bytes().to_vec();
        mdat_to_eof.extend_from_slice(b"mdat");
        mdat_to_eof.extend_from_slice(&[0u8; 40]);
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[8]), stco(&[100])]),
            mdat_to_eof,
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn largesize_mdat_complete_and_truncated() {
        let sizes = [10u32, 20];
        let dummy = moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&sizes), stco(&[0])]);
        let mdat_payload_start = (ftyp().len() + dummy.len() + 16) as u32;
        let moov = moov_with_stbl(vec![
            stsc(&[(1, 2)]),
            stsz_table(&sizes),
            stco(&[mdat_payload_start]),
        ]);
        let full = [ftyp(), moov, bx_large(b"mdat", &[0xEF; 30])].concat();
        assert_eq!(inspect_mp4(&full), Mp4State::CompleteFlat);
        assert_eq!(
            inspect_mp4(&full[..full.len() - 5]),
            Mp4State::IncompleteFlat
        );
    }

    #[test]
    fn multi_mdat_prefix_cut_after_early_mdat_is_incomplete() {
        // Two mdats, sample table referencing both. Cutting the file exactly after the FIRST
        // mdat leaves perfect top-level tiling (ftyp+moov+mdat) — only sample-extent coverage
        // catches the missing second mdat.
        let sizes = [10u32, 20];
        let dummy = moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&sizes), stco(&[0, 0])]);
        let mdat1_payload = (ftyp().len() + dummy.len() + 8) as u32;
        let mdat2_payload = mdat1_payload + 10 + 8;
        let moov = moov_with_stbl(vec![
            stsc(&[(1, 1)]),
            stsz_table(&sizes),
            stco(&[mdat1_payload, mdat2_payload]),
        ]);
        let full = [
            ftyp(),
            moov,
            bx(b"mdat", &[1u8; 10]),
            bx(b"mdat", &[2u8; 20]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&full), Mp4State::CompleteFlat);
        let cut = ftyp().len() + dummy.len() + 8 + 10;
        assert_eq!(inspect_mp4(&full[..cut]), Mp4State::IncompleteFlat);
    }

    #[test]
    fn chunk_extent_overrunning_mdat_is_incomplete() {
        // The chunk STARTS inside mdat but its samples run past the mdat end: the max(stco)
        // heuristic would pass this; extent coverage must not.
        let sizes = [10u32, 20];
        let dummy = moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&sizes), stco(&[0])]);
        let mdat_payload_start = (ftyp().len() + dummy.len() + 8) as u32;
        let moov = moov_with_stbl(vec![
            stsc(&[(1, 2)]),
            stsz_table(&sizes),
            stco(&[mdat_payload_start]),
        ]);
        // mdat holds only 25 of the 30 referenced bytes.
        let file = [ftyp(), moov, bx(b"mdat", &[0u8; 25])].concat();
        assert_eq!(inspect_mp4(&file), Mp4State::IncompleteFlat);
    }

    #[test]
    fn uuid_box_is_skipped() {
        let mut with_uuid = flat_mp4(&[10, 20], 2);
        let mut uuid_payload = [7u8; 16].to_vec(); // 16-byte user type
        uuid_payload.extend_from_slice(b"vendor-data");
        with_uuid.extend_from_slice(&bx(b"uuid", &uuid_payload));
        assert_eq!(inspect_mp4(&with_uuid), Mp4State::CompleteFlat);
    }

    #[test]
    fn stz2_is_ambiguous() {
        let file = [
            ftyp(),
            moov_with_stbl(vec![
                stsc(&[(1, 1)]),
                bx(b"stz2", &[0u8; 12]),
                stsz_table(&[10]),
                stco(&[64]),
            ]),
            bx(b"mdat", &[0u8; 10]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn missing_or_empty_mdat_is_incomplete() {
        let no_mdat = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10]), stco(&[64])]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&no_mdat), Mp4State::IncompleteFlat);
        let empty_mdat = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10]), stco(&[64])]),
            bx(b"mdat", &[]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&empty_mdat), Mp4State::IncompleteFlat);
    }

    #[test]
    fn trailing_garbage_is_incomplete() {
        let mut file = flat_mp4(&[10, 20], 2);
        file.extend_from_slice(&[0xFF; 5]); // shorter than a box header
        assert_eq!(inspect_mp4(&file), Mp4State::IncompleteFlat);
    }

    #[test]
    fn empty_chunk_table_track_is_complete() {
        // A sample-less helper track (empty stco) references no bytes and must not block an
        // otherwise complete file.
        let sizes = [10u32, 20];
        let extra_trak = bx(
            b"trak",
            &bx(
                b"mdia",
                &bx(
                    b"minf",
                    &bx(
                        b"stbl",
                        &[stsc(&[(1, 1)]), stsz_table(&[]), stco(&[])].concat(),
                    ),
                ),
            ),
        );
        let dummy = {
            let mut m = moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&sizes), stco(&[0])]);
            let inner_len = m.len() - 8 + extra_trak.len();
            m.splice(0..4, ((inner_len + 8) as u32).to_be_bytes());
            m.extend_from_slice(&extra_trak);
            m
        };
        let mdat_payload_start = (ftyp().len() + dummy.len() + 8) as u32;
        let moov = {
            let mut m = moov_with_stbl(vec![
                stsc(&[(1, 2)]),
                stsz_table(&sizes),
                stco(&[mdat_payload_start]),
            ]);
            let inner_len = m.len() - 8 + extra_trak.len();
            m.splice(0..4, ((inner_len + 8) as u32).to_be_bytes());
            m.extend_from_slice(&extra_trak);
            m
        };
        let file = [ftyp(), moov, bx(b"mdat", &[0u8; 30])].concat();
        assert_eq!(inspect_mp4(&file), Mp4State::CompleteFlat);
    }

    #[test]
    fn all_empty_tracks_certify_nothing() {
        // Every track sample-less => no sample coverage was proven about the mdat bytes at all;
        // an initialized-but-unpopulated moov must not deliver.
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[]), stsz_table(&[]), stco(&[])]),
            bx(b"mdat", &[0u8; 30]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn empty_track_without_stsz_is_ambiguous() {
        // A helper track passes only with an EXPLICIT zero-sample stsz; a missing stsz is
        // spec-violating and must not ride along beside a valid main track.
        let bad_helper = bx(
            b"trak",
            &bx(
                b"mdia",
                &bx(b"minf", &bx(b"stbl", &[stsc(&[]), stco(&[])].concat())),
            ),
        );
        let sizes = [10u32, 20];
        let with_helper = |offs: &[u32]| {
            let mut moov = moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&sizes), stco(offs)]);
            let inner_len = moov.len() - 8 + bad_helper.len();
            moov.splice(0..4, ((inner_len + 8) as u32).to_be_bytes());
            moov.extend_from_slice(&bad_helper);
            moov
        };
        let dummy = with_helper(&[0]);
        let mdat_payload_start = (ftyp().len() + dummy.len() + 8) as u32;
        let file = [
            ftyp(),
            with_helper(&[mdat_payload_start]),
            bx(b"mdat", &[0u8; 30]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn child_box_flood_is_ambiguous() {
        // A moov stuffed with thousands of 8-byte boxes is an allocation-amplification payload,
        // not a video: the walk must bail (Ambiguous), not materialize a span per box. The
        // fixture carries a VALID populated trak so that only the cap can reject it.
        let flood: Vec<u8> = std::iter::repeat_with(|| bx(b"free", &[]))
            .take(2000)
            .flatten()
            .collect();
        let file = assemble_flat(
            |offs| {
                moov_with(
                    &flood,
                    vec![stsc(&[(1, 2)]), stsz_table(&[10, 20]), stco(offs)],
                )
            },
            &[30],
            30,
        );
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn top_level_mdat_flood_is_ambiguous() {
        // Same bound at the top level: trailing thousands of empty mdat boxes (which tile
        // perfectly and would otherwise leave the file complete) must trip the cap.
        let mut file = flat_mp4(&[10, 20], 2);
        for _ in 0..2000 {
            file.extend_from_slice(&bx(b"mdat", &[]));
        }
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn all_zero_size_samples_certify_nothing() {
        // Zero-length extents "fit" anywhere without proving a single media byte is present: a
        // doctored all-zero stsz must not count as coverage.
        let file = assemble_flat(
            |offs| moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&[0, 0]), stco(offs)]),
            &[0],
            8,
        );
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn stsc_run_flood_is_ambiguous() {
        // A box-length-consistent stsc with an absurd run count is an allocation payload; the
        // cap must reject it before materializing the run table.
        let runs: Vec<(u32, u32)> = (0..65_537).map(|i| (i + 1, 1)).collect();
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&runs), stsz_table(&[10]), stco(&[64])]),
            bx(b"mdat", &[0u8; 16]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn empty_chunk_table_with_declared_samples_is_ambiguous() {
        // An stsz DECLARING samples while stco holds no chunk to place them is malformed — the
        // sample-less early return must not certify it.
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10, 20]), stco(&[])]),
            bx(b"mdat", &[0u8; 30]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn undersized_stsz_box_is_ambiguous() {
        // An stsz whose box ends before its fixed fields must not read sample_size/sample_count
        // out of the next sibling's bytes — that could certify malformed media as complete.
        let tiny_stsz = bx(b"stsz", &full_box(&[]));
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), tiny_stsz, stco(&[64])]),
            bx(b"mdat", &[0u8; 30]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn multi_run_stsc_walks_runs_correctly() {
        // Two stsc runs: chunks 1-2 hold 2 samples each, chunk 3 holds 1 — pins the run-advance
        // arithmetic (a mutant that never advances runs, or advances too eagerly, either flips
        // real-world multi-run files to AmbiguousBmff or miscomputes extents).
        let sizes = [10u32, 20, 30, 40, 50];
        let build = |mdat_len: usize| {
            assemble_flat(
                |offs| {
                    moov_with_stbl(vec![
                        stsc(&[(1, 2), (3, 1)]),
                        stsz_table(&sizes),
                        stco(offs),
                    ])
                },
                &[30, 70, 50],
                mdat_len,
            )
        };
        let full = build(150);
        assert_eq!(inspect_mp4(&full), Mp4State::CompleteFlat);
        // The same tables over an mdat missing the last chunk's tail must read incomplete.
        assert_eq!(
            inspect_mp4(&build(150 - 10)),
            Mp4State::IncompleteFlat,
            "short mdat under multi-run tables"
        );
    }

    #[test]
    fn double_moov_is_ambiguous() {
        let extra_moov = moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10]), stco(&[0])]);
        let mut file = flat_mp4(&[10, 20], 2);
        file.extend_from_slice(&extra_moov);
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn stsz_declaring_more_samples_than_chunks_consume_is_ambiguous() {
        // stsc x stco consume 2 samples but stsz declares 3: the trailing sample's bytes are
        // unaccounted for, so completeness cannot be certified.
        let file = assemble_flat(
            |offs| moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10, 20, 30]), stco(offs)]),
            &[10, 20],
            60,
        );
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn trakless_moov_is_ambiguous() {
        let file = [ftyp(), bx(b"moov", &[]), bx(b"mdat", &[0u8; 8])].concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn constant_sample_size_tables_are_supported() {
        let build = |mdat_len: usize| {
            assemble_flat(
                |offs| moov_with_stbl(vec![stsc(&[(1, 4)]), stsz_const(10, 4), stco(offs)]),
                &[40],
                mdat_len,
            )
        };
        assert_eq!(inspect_mp4(&build(40)), Mp4State::CompleteFlat);
        // An mdat holding only 25 of the 40 referenced bytes must read incomplete — pins the
        // constant-size extent arithmetic (a mutant returning 0-byte extents would pass this).
        assert_eq!(inspect_mp4(&build(25)), Mp4State::IncompleteFlat);
    }

    #[test]
    fn co64_offsets_are_supported() {
        let build = || {
            assemble_flat(
                |offs| moov_with_stbl(vec![stsc(&[(1, 2)]), stsz_table(&[10, 20]), co64(offs)]),
                &[30],
                30,
            )
        };
        let full = build();
        assert_eq!(inspect_mp4(&full), Mp4State::CompleteFlat);
        assert_eq!(
            inspect_mp4(&full[..full.len() - 5]),
            Mp4State::IncompleteFlat
        );
    }

    #[test]
    fn tiny_largesize_is_ambiguous_and_terminates() {
        // size32 == 1 with largesize < 16 is internally inconsistent; without the guard the
        // walker would loop forever at the same offset. The test terminating IS the assertion.
        let mut file = flat_mp4(&[10, 20], 2);
        file.extend_from_slice(&1u32.to_be_bytes());
        file.extend_from_slice(b"free");
        file.extend_from_slice(&0u64.to_be_bytes()); // largesize 0
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn offset_table_count_beyond_its_box_is_ambiguous() {
        // An stco DECLARING 3 entries while its box holds 2 must be rejected by the count-bound
        // check before any allocation/iteration (the same bound caps a u32::MAX entry count).
        let mut p = 3u32.to_be_bytes().to_vec();
        p.extend_from_slice(&64u32.to_be_bytes());
        p.extend_from_slice(&96u32.to_be_bytes());
        let lying_stco = bx(b"stco", &full_box(&p));
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 1)]), stsz_table(&[10, 20]), lying_stco]),
            bx(b"mdat", &[0u8; 30]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn zero_samples_per_chunk_is_ambiguous() {
        let file = [
            ftyp(),
            moov_with_stbl(vec![stsc(&[(1, 0)]), stsz_table(&[]), stco(&[64])]),
            bx(b"mdat", &[0u8; 8]),
        ]
        .concat();
        assert_eq!(inspect_mp4(&file), Mp4State::AmbiguousBmff);
    }

    #[test]
    fn malformed_stsc_runs_are_ambiguous() {
        // First run must start at chunk 1; runs must be strictly increasing.
        for entries in [&[(2u32, 1u32)][..], &[(1, 1), (1, 1)][..]] {
            let file = [
                ftyp(),
                moov_with_stbl(vec![stsc(entries), stsz_table(&[10]), stco(&[64])]),
                bx(b"mdat", &[0u8; 16]),
            ]
            .concat();
            assert_eq!(
                inspect_mp4(&file),
                Mp4State::AmbiguousBmff,
                "entries {entries:?}"
            );
        }
    }

    #[test]
    fn video_geometry_reads_the_video_track_size_and_movie_duration() {
        // Audio track first, as WeChat/QuickTime often order them: it must not be picked.
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 1000, 60_500),
                soun_trak(tkhd(0, IDENTITY, 0, 0)),
                vide_trak(tkhd(0, IDENTITY, 1920, 1080), None),
            ]
            .concat(),
        );
        let file = [ftyp(), moov, bx(b"mdat", &[0xAB; 16])].concat();
        assert_eq!(
            video_geometry(&file),
            Some(VideoGeometry {
                width: 1920,
                height: 1080,
                duration: Duration::from_millis(60_500),
            })
        );
    }

    #[test]
    fn video_geometry_reads_version_1_tkhd_and_mvhd() {
        let moov = bx(
            b"moov",
            &[
                mvhd(1, 1000, 60_500),
                vide_trak(tkhd(1, IDENTITY, 1280, 720), None),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), moov].concat()),
            Some(VideoGeometry {
                width: 1280,
                height: 720,
                duration: Duration::from_millis(60_500),
            })
        );
    }

    #[test]
    fn video_geometry_turns_portrait_recordings_and_finds_a_trailing_moov() {
        // A phone portrait recording: landscape-coded with a 90° matrix, moov after mdat.
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 600, 3_000),
                vide_trak(tkhd(0, QUARTER_TURN, 1920, 1080), None),
            ]
            .concat(),
        );
        let file = [ftyp(), bx(b"mdat", &[0xAB; 16]), moov].concat();
        assert_eq!(
            video_geometry(&file),
            Some(VideoGeometry {
                width: 1080,
                height: 1920,
                duration: Duration::from_secs(5),
            })
        );
    }

    #[test]
    fn video_geometry_does_not_treat_a_zero_matrix_as_a_quarter_turn() {
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 1000, 1000),
                vide_trak(
                    tkhd(0, ZERO_MATRIX, 1, 1),
                    Some(stsd_visual(1920, 1080, None)),
                ),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), moov].concat()).map(|g| (g.width, g.height)),
            Some((1920, 1080))
        );
    }

    #[test]
    fn video_geometry_ignores_stsd_with_zero_entry_count() {
        let mut stsd_payload = 0u32.to_be_bytes().to_vec();
        // A trailing visual entry must not be read when entry_count says there are none.
        stsd_payload.extend(avc1(1920, 1080, None));
        let lying_stsd = bx(b"stsd", &full_box(&stsd_payload));
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 1000, 1000),
                vide_trak(tkhd(0, IDENTITY, 1, 1), Some(lying_stsd)),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), moov].concat()),
            Some(VideoGeometry {
                width: 1,
                height: 1,
                duration: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn video_geometry_ignores_a_truncated_visual_sample_entry() {
        // Width/height sit at +24, but a VisualSampleEntry shorter than 78 bytes is not trusted.
        let mut p = vec![0u8; 6];
        p.extend_from_slice(&1u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 16]);
        p.extend_from_slice(&1920u16.to_be_bytes());
        p.extend_from_slice(&1080u16.to_be_bytes());
        let mut stsd_payload = 1u32.to_be_bytes().to_vec();
        stsd_payload.extend(bx(b"avc1", &p));
        let short_stsd = bx(b"stsd", &full_box(&stsd_payload));
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 1000, 1000),
                vide_trak(tkhd(0, IDENTITY, 1, 1), Some(short_stsd)),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), moov].concat()),
            Some(VideoGeometry {
                width: 1,
                height: 1,
                duration: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn video_geometry_keeps_a_real_square_video() {
        assert_eq!(
            video_geometry(&video_geometry_file(1080, 1080, 1000, 1000)),
            Some(VideoGeometry {
                width: 1080,
                height: 1080,
                duration: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn video_geometry_falls_back_from_placeholder_tkhd_to_sample_entry() {
        // 1×1 tkhd is a muxer placeholder, not a 1-pixel video; stsd has the coded size.
        let moov = bx(
            b"moov",
            &[
                mvhd(0, 1000, 2000),
                vide_trak(tkhd(0, IDENTITY, 1, 1), Some(stsd_visual(1920, 1080, None))),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), moov].concat()),
            Some(VideoGeometry {
                width: 1920,
                height: 1080,
                duration: Duration::from_secs(2),
            })
        );
    }

    #[test]
    fn video_geometry_applies_pasp_only_on_the_sample_entry_fallback() {
        // tkhd already holds presentation size: a 4:3 pasp on the sample must not be multiplied
        // again. A 1×1 tkhd with the same pasp must fold it into the coded size.
        let presentational = bx(
            b"moov",
            &[
                mvhd(0, 1000, 1000),
                vide_trak(
                    tkhd(0, IDENTITY, 1920, 1080),
                    Some(stsd_visual(1440, 1080, Some((4, 3)))),
                ),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), presentational].concat()).map(|g| (g.width, g.height)),
            Some((1920, 1080))
        );

        let placeholder = bx(
            b"moov",
            &[
                mvhd(0, 1000, 1000),
                vide_trak(
                    tkhd(0, IDENTITY, 1, 1),
                    Some(stsd_visual(1440, 1080, Some((4, 3)))),
                ),
            ]
            .concat(),
        );
        assert_eq!(
            video_geometry(&[ftyp(), placeholder].concat()).map(|g| (g.width, g.height)),
            Some((1920, 1080))
        );
    }

    #[test]
    fn video_geometry_keeps_placeholder_tkhd_when_no_better_sample_size_exists() {
        // Collapsing 1×1 to 0×0 is not a layout fix; keep the declared size so the case stays
        // distinguishable from "no video track".
        assert_eq!(
            video_geometry(&video_geometry_file(1, 1, 1000, 1000)),
            Some(VideoGeometry {
                width: 1,
                height: 1,
                duration: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn video_geometry_is_none_without_a_sized_video_track() {
        assert_eq!(video_geometry(b"not a video, just bytes"), None);
        let audio_only = bx(
            b"moov",
            &[mvhd(0, 1000, 1000), soun_trak(tkhd(0, IDENTITY, 0, 0))].concat(),
        );
        assert_eq!(video_geometry(&[ftyp(), audio_only].concat()), None);
        let unsized_video = bx(b"moov", &vide_trak(tkhd(0, IDENTITY, 0, 0), None));
        assert_eq!(video_geometry(&[ftyp(), unsized_video].concat()), None);
        let truncated = [ftyp(), b"\x00\x00\x00\x10moo".to_vec()].concat();
        assert_eq!(video_geometry(&truncated), None);
    }
}
