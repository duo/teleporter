use crate::domain::{
    AlbumGroupId, BridgeDirection, CardPart, ContactPart, DeliveryTarget, ForwardPart,
    LocationPart, ManagementHeader, MediaKind, MediaPart, MediaSource, MessagePart, PartRef,
    PollPart, RenderItem, RenderItemId, RenderLoss, RenderedMessage, ResolvedMessage,
    ResolvedReply, SenderBadge, StickerPart, TelegramMediaInput, TelegramRenderMessage,
    TelegramRenderPlan, TelegramRenderTarget, TelegramTextEntity, TelegramTextEntityKind, TextPart,
    UnsupportedPart,
};
use crate::services::transcode;

#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramRenderer;

impl TelegramRenderer {
    pub fn render(
        &self,
        mut resolved: ResolvedMessage,
    ) -> Result<RenderedMessage<TelegramRenderMessage>, TelegramRenderError> {
        if resolved.context.direction() != BridgeDirection::RemoteToTelegram {
            return Err(TelegramRenderError::WrongDirection);
        }
        if !matches!(resolved.context.stage.target, DeliveryTarget::Telegram(_)) {
            return Err(TelegramRenderError::NonTelegramTarget);
        }

        let plan = render_plan(&mut resolved);
        Ok(RenderedMessage { resolved, plan })
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum TelegramRenderError {
    #[error("Telegram renderer received a message from the wrong direction")]
    WrongDirection,

    #[error("Telegram renderer requires a Telegram delivery target")]
    NonTelegramTarget,
}

/// Telegram's hard cap for one text message, in UTF-16 code units. A longer send is rejected
/// wholesale (`MESSAGE_TOO_LONG`), so the renderer splits into multiple messages instead.
pub(crate) const TELEGRAM_TEXT_LIMIT_UTF16: usize = 4096;

/// Telegram's hard cap for a media caption, in UTF-16 code units. A longer caption rejects the
/// whole media send (`MEDIA_CAPTION_TOO_LONG`), so an overflowing body moves to its own text
/// message(s) — the docs/rendering-rules.md "text fallback".
const TELEGRAM_CAPTION_LIMIT_UTF16: usize = 1024;

fn render_plan(resolved: &mut ResolvedMessage) -> TelegramRenderPlan {
    let parts = std::mem::take(&mut resolved.message.parts);
    // A lone media part stands on its own (it is sent as the photo/video itself), but media that
    // travels with other parts keeps an inline `[图片]`/`[视频]`/… placeholder so the text flow shows
    // where each attachment sat. A placeholder is shown only when the message has more than one
    // segment.
    let keep_media_placeholder = parts.len() > 1;
    let mut text_parts = Vec::new();
    let mut media_parts = Vec::new();
    let mut sticker_parts = Vec::new();
    let mut other_items = Vec::new();
    let mut losses = Vec::new();

    for (index, part) in parts.into_iter().enumerate() {
        match part {
            MessagePart::Text(text) => text_parts.push((index, text)),
            MessagePart::Media(media) => {
                if keep_media_placeholder {
                    text_parts.push((index, TextPart::plain(media_kind_label(media.kind))));
                }
                media_parts.push((index, media));
            }
            MessagePart::Sticker(sticker) => sticker_parts.push((index, sticker)),
            MessagePart::Location(location) => {
                other_items.push(location_item(resolved, index, location))
            }
            MessagePart::Card(card) => other_items.push(card_item(resolved, index, &card)),
            MessagePart::Contact(contact) => {
                let fallback = contact_fallback(&contact);
                losses.push(loss(
                    index,
                    "contact rendered as fallback text",
                    fallback.clone(),
                ));
                text_parts.push((index, TextPart::plain(fallback)));
            }
            MessagePart::Forward(forward) => {
                let fallback = forward_fallback(&forward);
                losses.push(loss(
                    index,
                    "forward rendered as fallback text",
                    fallback.clone(),
                ));
                text_parts.push((index, TextPart::plain(fallback)));
            }
            MessagePart::Poll(poll) => {
                let fallback = poll_fallback(&poll);
                losses.push(loss(
                    index,
                    "poll rendered as fallback text",
                    fallback.clone(),
                ));
                text_parts.push((index, TextPart::plain(fallback)));
            }
            MessagePart::Unsupported(unsupported) => {
                let fallback = unsupported_fallback(&unsupported);
                losses.push(RenderLoss {
                    source_part: Some(PartRef { index }),
                    reason: format!("unsupported part: {}", unsupported.label),
                    fallback: unsupported.fallback,
                });
                text_parts.push((index, TextPart::plain(fallback)));
            }
        }
    }

    let text = join_text_parts(&text_parts);
    let mut media_items = render_media_items(resolved, &text_parts, &text, &media_parts, &losses);
    if !media_items.is_empty() {
        for (index, sticker) in &sticker_parts {
            let alt = sticker.alt.clone().unwrap_or_default();
            // The alt is peer-controlled wire data (OneBot `summary`) with no length bound; over
            // the caption cap Telegram would reject the whole Photo send
            // (MEDIA_CAPTION_TOO_LONG). Alt is metadata rather than body, so truncate — same
            // relief as a non-first sticker in render_sticker_items.
            let alt_truncated = utf16_len(&alt) > TELEGRAM_CAPTION_LIMIT_UTF16;
            let content = if alt_truncated {
                truncate_utf16(&alt, TELEGRAM_CAPTION_LIMIT_UTF16)
            } else {
                alt.clone()
            };
            let caption = if content.is_empty() {
                None
            } else {
                Some(content.clone())
            };
            let mut item = render_item(
                resolved,
                false,
                vec![PartRef { index: *index }],
                TelegramRenderMessage {
                    reply_to: None,
                    target: TelegramRenderTarget::Photo {
                        media: TelegramMediaInput::Source(sticker.source.clone()),
                        caption,
                        spoiler: resolved.context.stage.display.body_spoiler,
                    },
                    content,
                    entities: Vec::new(),
                },
            );
            if alt_truncated {
                item.losses.push(loss(
                    *index,
                    "sticker alt truncated to the Telegram caption limit",
                    alt,
                ));
            }
            media_items.push(item);
        }
        media_items.extend(other_items);
        assign_item_ids(&mut media_items);
        return TelegramRenderPlan { items: media_items };
    }

    let mut sticker_items =
        render_sticker_items(resolved, &text_parts, &text, &sticker_parts, &losses);
    if !sticker_items.is_empty() {
        sticker_items.extend(other_items);
        assign_item_ids(&mut sticker_items);
        return TelegramRenderPlan {
            items: sticker_items,
        };
    }

    if !text.is_empty() {
        let mut items = text_items(resolved, source_refs(&text_parts), &text);
        if let Some(first) = items.first_mut() {
            first.losses = losses;
        }
        for (position, item) in items.into_iter().enumerate() {
            other_items.insert(position, item);
        }
    }

    if other_items.is_empty() {
        other_items.push(empty_fallback_item(resolved));
    }

    assign_item_ids(&mut other_items);
    TelegramRenderPlan { items: other_items }
}

fn render_media_items(
    resolved: &ResolvedMessage,
    text_parts: &[(usize, TextPart)],
    text: &str,
    media_parts: &[(usize, MediaPart)],
    inherited_losses: &[RenderLoss],
) -> Vec<RenderItem<TelegramRenderMessage>> {
    let album_groups = image_album_groups(media_parts);
    let mut items = Vec::new();
    // Caption-overflow relief valves. The whole body (header + text, first media) LEADS the run;
    // a non-first media's own oversized caption TRAILS it — inserting mid-run would split the
    // album into separate sends (the deliverer batches only CONSECUTIVE same-group items).
    let mut leading_text_items: Vec<RenderItem<TelegramRenderMessage>> = Vec::new();
    let mut trailing_caption_items: Vec<RenderItem<TelegramRenderMessage>> = Vec::new();

    for (media_position, (index, media)) in media_parts.iter().enumerate() {
        let is_first = media_position == 0;
        let caption_text = if is_first {
            join_caption(text, &media.caption)
        } else {
            TextPart::concat_plain(&media.caption)
        };
        let (mut content, mut entities) = if is_first {
            with_sender_prefix(resolved, &caption_text)
        } else {
            (caption_text.clone(), Vec::new())
        };
        let mut source_parts = vec![PartRef { index: *index }];
        if is_first {
            // `source_refs` also carries this media's own inline placeholder (added to `text_parts`
            // with the media's index), so de-duplicate to keep each contributing part listed once.
            source_parts.extend(source_refs(text_parts));
            dedup_part_refs(&mut source_parts);
        }
        // Over the caption cap the whole send would be rejected (MEDIA_CAPTION_TOO_LONG): move the
        // body to its own text message(s) and send the media caption-less.
        if utf16_len(&content) > TELEGRAM_CAPTION_LIMIT_UTF16 {
            if is_first {
                leading_text_items = text_items(resolved, source_parts.clone(), &caption_text);
            } else {
                trailing_caption_items.extend(plain_text_items(
                    resolved,
                    vec![PartRef { index: *index }],
                    &caption_text,
                ));
            }
            content = String::new();
            entities = Vec::new();
        }
        let caption = if content.is_empty() {
            None
        } else {
            Some(content.clone())
        };
        let target =
            telegram_media_target(media, caption, resolved.context.stage.display.body_spoiler);
        let mut item = render_item(
            resolved,
            is_first,
            source_parts,
            TelegramRenderMessage {
                // With a leading text item, THAT carries the reply (and becomes the primary once
                // ids are assigned); the media follow bare.
                reply_to: reply_to(resolved, is_first && leading_text_items.is_empty()),
                target,
                content,
                entities,
            },
        );
        item.album_group = album_groups[media_position];
        items.push(item);
    }

    let mut all = leading_text_items;
    all.extend(items);
    all.extend(trailing_caption_items);
    if let Some(first) = all.first_mut() {
        first.losses.extend(inherited_losses.iter().cloned());
    }
    all
}

/// Tags each maximal run of ≥2 consecutive album-able images with a shared [`AlbumGroupId`] so the
/// deliverer batches them into one Telegram album. Returns one entry per `media_parts` slot. Only
/// `MediaKind::Image` qualifies: videos/voice/files keep their own messages, a lone image stays a
/// single photo, and a run broken by a non-image (e.g. `image, video, image`) yields two separate
/// single images rather than one reordered album. An image whose BYTES sniff as WEBP/WEBM breaks a
/// run the same way: the send layer reroutes such bytes to a set-less sticker document
/// (`album_photo_source` → `Individual`), which cannot sit inside a photo album — grouping one
/// would make the sender peel it off and send it ahead of the album chunk, visibly reordering the
/// chat. Ungrouped members degrade to individual photo sends in source order.
fn image_album_groups(media_parts: &[(usize, MediaPart)]) -> Vec<Option<AlbumGroupId>> {
    let mut groups = vec![None; media_parts.len()];
    let mut next_group = 0u32;
    let mut position = 0;
    while position < media_parts.len() {
        if !albumable_image(&media_parts[position].1) {
            position += 1;
            continue;
        }
        let run_start = position;
        while position < media_parts.len() && albumable_image(&media_parts[position].1) {
            position += 1;
        }
        if position - run_start >= 2 {
            let group = AlbumGroupId(next_group);
            next_group += 1;
            for slot in groups[run_start..position].iter_mut() {
                *slot = Some(group);
            }
        }
    }
    groups
}

/// Whether an image part may join a photo album. Sniffing is BYTES-only on purpose: the sender
/// never reroutes a `Url` member (it is uploaded as a photo regardless of what the URL points at),
/// so only byte-backed WEBP/WEBM members are excluded from grouping.
fn albumable_image(part: &MediaPart) -> bool {
    if part.kind != MediaKind::Image {
        return false;
    }
    match &part.source {
        MediaSource::Bytes { bytes } => !transcode::is_webp(bytes) && !transcode::is_webm(bytes),
        MediaSource::Url(_) | MediaSource::PlatformFile { .. } => true,
    }
}

fn render_sticker_items(
    resolved: &ResolvedMessage,
    text_parts: &[(usize, TextPart)],
    text: &str,
    sticker_parts: &[(usize, StickerPart)],
    inherited_losses: &[RenderLoss],
) -> Vec<RenderItem<TelegramRenderMessage>> {
    if sticker_parts.is_empty() {
        return Vec::new();
    }

    if sticker_parts.len() == 1 {
        let (index, sticker) = &sticker_parts[0];
        // A lone sticker always renders as a native Telegram sticker, even when text travels with
        // it: a sticker can't carry a caption, so the sender header rides in an inline button
        // label below it. A Telegram sticker has nowhere to show co-text, so the text parts are
        // dropped from the rendered message. The text parts are still recorded as source parts and
        // a RenderLoss so the drop is traceable (RenderLoss logs at debug, not warn).
        let mut source_parts = vec![PartRef { index: *index }];
        source_parts.extend(source_refs(text_parts));
        let mut item = render_item(
            resolved,
            true,
            source_parts,
            TelegramRenderMessage {
                reply_to: reply_to(resolved, true),
                target: TelegramRenderTarget::Sticker {
                    media: TelegramMediaInput::Source(sticker.source.clone()),
                    // Plain text on purpose: an inline button label cannot carry message
                    // entities, so neither the sender's nor the group's custom-emoji badge
                    // renders on the button face.
                    header_button: Some(format!("{}:", sender_header(resolved))),
                },
                content: sticker.alt.clone().unwrap_or_default(),
                entities: Vec::new(),
            },
        );
        item.losses.extend(inherited_losses.iter().cloned());
        if !text.is_empty() {
            item.losses.push(RenderLoss {
                source_part: None,
                reason: "text dropped: a Telegram sticker cannot carry a caption".to_owned(),
                fallback: vec![TextPart::plain(text)],
            });
        }
        return vec![item];
    }

    let mut leading_text_items: Vec<RenderItem<TelegramRenderMessage>> = Vec::new();
    let mut items = Vec::new();
    for (position, (index, sticker)) in sticker_parts.iter().enumerate() {
        let is_first = position == 0;
        let caption_text = if is_first {
            let alt = sticker.alt.clone().unwrap_or_default();
            join_optional_text(text, &alt)
        } else {
            sticker.alt.clone().unwrap_or_default()
        };
        let (mut content, mut entities) = if is_first {
            with_sender_prefix(resolved, &caption_text)
        } else {
            (caption_text.clone(), Vec::new())
        };
        let mut source_parts = vec![PartRef { index: *index }];
        if is_first {
            source_parts.extend(source_refs(text_parts));
        }
        // Same caption-cap relief as render_media_items: over the cap, the body leads as text. A
        // NON-first sticker's oversized alt is metadata rather than body — truncate it instead of
        // spilling a text item, and record the loss.
        let mut alt_truncated = false;
        if utf16_len(&content) > TELEGRAM_CAPTION_LIMIT_UTF16 {
            if is_first {
                leading_text_items = text_items(resolved, source_parts.clone(), &caption_text);
                content = String::new();
                entities = Vec::new();
            } else {
                content = truncate_utf16(&content, TELEGRAM_CAPTION_LIMIT_UTF16);
                alt_truncated = true;
            }
        }
        let caption = if content.is_empty() {
            None
        } else {
            Some(content.clone())
        };
        let mut item = render_item(
            resolved,
            is_first,
            source_parts,
            TelegramRenderMessage {
                reply_to: reply_to(resolved, is_first && leading_text_items.is_empty()),
                target: TelegramRenderTarget::Photo {
                    media: TelegramMediaInput::Source(sticker.source.clone()),
                    caption,
                    spoiler: resolved.context.stage.display.body_spoiler,
                },
                content,
                entities,
            },
        );
        if alt_truncated {
            item.losses.push(loss(
                *index,
                "sticker alt truncated to the Telegram caption limit",
                caption_text.clone(),
            ));
        }
        items.push(item);
    }

    let mut all = leading_text_items;
    all.extend(items);
    if let Some(first) = all.first_mut() {
        first.losses.extend(inherited_losses.iter().cloned());
    }
    all
}

fn text_item(
    resolved: &ResolvedMessage,
    source_parts: Vec<PartRef>,
    text: &str,
) -> RenderItem<TelegramRenderMessage> {
    text_items(resolved, source_parts, text)
        .into_iter()
        .next()
        .expect("text_items always yields at least one item")
}

/// The body as one or more Text items: header + reply on the first, later chunks plain (with the
/// collapse spoiler re-applied per chunk by the splitter). One item for anything within the
/// Telegram limit — the pre-split shape is unchanged.
fn text_items(
    resolved: &ResolvedMessage,
    source_parts: Vec<PartRef>,
    text: &str,
) -> Vec<RenderItem<TelegramRenderMessage>> {
    let (content, entities) = with_sender_prefix(resolved, text);
    split_rendered_text(content, entities, TELEGRAM_TEXT_LIMIT_UTF16)
        .into_iter()
        .enumerate()
        .map(|(position, (content, entities))| {
            let first = position == 0;
            render_item(
                resolved,
                first,
                if first {
                    source_parts.clone()
                } else {
                    Vec::new()
                },
                TelegramRenderMessage {
                    reply_to: reply_to(resolved, first),
                    target: TelegramRenderTarget::Text,
                    content,
                    entities,
                },
            )
        })
        .collect()
}

/// Plain (header-less) text items for an overflowing non-first media caption, split at the text
/// limit.
fn plain_text_items(
    resolved: &ResolvedMessage,
    source_parts: Vec<PartRef>,
    text: &str,
) -> Vec<RenderItem<TelegramRenderMessage>> {
    split_rendered_text(text.to_owned(), Vec::new(), TELEGRAM_TEXT_LIMIT_UTF16)
        .into_iter()
        .enumerate()
        .map(|(position, (content, entities))| {
            render_item(
                resolved,
                false,
                if position == 0 {
                    source_parts.clone()
                } else {
                    Vec::new()
                },
                TelegramRenderMessage {
                    reply_to: None,
                    target: TelegramRenderTarget::Text,
                    content,
                    entities,
                },
            )
        })
        .collect()
}

fn location_item(
    resolved: &ResolvedMessage,
    index: usize,
    location: LocationPart,
) -> RenderItem<TelegramRenderMessage> {
    render_item(
        resolved,
        false,
        vec![PartRef { index }],
        TelegramRenderMessage {
            reply_to: None,
            target: TelegramRenderTarget::Location(location.clone()),
            content: location
                .title
                .clone()
                .or(location.address.clone())
                .unwrap_or_else(|| format!("{},{}", location.latitude, location.longitude)),
            entities: Vec::new(),
        },
    )
}

fn empty_fallback_item(resolved: &ResolvedMessage) -> RenderItem<TelegramRenderMessage> {
    let fallback = "[空消息]";
    let mut item = text_item(resolved, Vec::new(), fallback);
    item.losses.push(RenderLoss {
        source_part: None,
        reason: "empty message rendered as fallback text".to_owned(),
        fallback: vec![TextPart::plain(fallback)],
    });
    item
}

fn render_item(
    resolved: &ResolvedMessage,
    primary: bool,
    source_parts: Vec<PartRef>,
    target: TelegramRenderMessage,
) -> RenderItem<TelegramRenderMessage> {
    let _ = resolved;
    RenderItem {
        item_id: RenderItemId::primary(),
        source_parts,
        target,
        primary,
        losses: Vec::new(),
        album_group: None,
    }
}

fn assign_item_ids(items: &mut [RenderItem<TelegramRenderMessage>]) {
    for (index, item) in items.iter_mut().enumerate() {
        item.item_id = RenderItemId::from_index(index);
        item.primary = index == 0;
        // Only the primary item carries the cross-platform reply. A standalone item built as
        // "primary" (e.g. a card) can end up after a text/media item in a multi-part message; clear
        // its reply here so the message replies exactly once.
        if !item.primary {
            item.target.reply_to = None;
        }
    }
}

fn telegram_media_target(
    media: &MediaPart,
    caption: Option<String>,
    spoiler: bool,
) -> TelegramRenderTarget {
    let input = TelegramMediaInput::Source(media.source.clone());
    match media.kind {
        MediaKind::Image => TelegramRenderTarget::Photo {
            media: input,
            caption,
            spoiler,
        },
        // A multi-frame GIF: Telegram's photo type would flatten it to one frame, so it ships as
        // an ANIMATED document (documentAttributeAnimated + gif MIME) and renders as a playing GIF.
        MediaKind::Animation => TelegramRenderTarget::Document {
            media: input,
            filename: media.filename.clone(),
            caption,
            spoiler,
            animated: true,
        },
        MediaKind::Video => TelegramRenderTarget::Video {
            media: input,
            filename: media.filename.clone(),
            caption,
            spoiler,
        },
        // Voice is audio — Telegram has no spoiler for it, so the collapse flag is dropped here.
        MediaKind::Voice => TelegramRenderTarget::Voice {
            media: input,
            caption,
        },
        MediaKind::Audio | MediaKind::File => TelegramRenderTarget::Document {
            media: input,
            filename: media.filename.clone(),
            caption,
            spoiler,
            animated: false,
        },
    }
}

/// The sender header split into (route prefix, talker name). The route prefix is the management
/// icon/group label shown before the talker (`👥 [group]`, `👤`, or empty for a routed chat); the
/// talker name is the sender (or the private-chat title). Splitting lets the custom-emoji avatar
/// badge sit right before the talker name rather than at the very front of the line.
fn sender_header_parts(resolved: &ResolvedMessage) -> (String, String) {
    let sender_name = resolved_sender_name(resolved);
    match &resolved.context.stage.display.management_header {
        None => (String::new(), sender_name.to_owned()),
        Some(ManagementHeader::Group { label, .. }) => {
            (format!("👥 [{label}]"), sender_name.to_owned())
        }
        Some(ManagementHeader::Private { title }) => {
            let name = title
                .as_deref()
                .filter(|title| !title.is_empty())
                .unwrap_or(sender_name);
            ("👤".to_owned(), name.to_owned())
        }
    }
}

/// The displayed talker name: the rule-renamed override when present, the source sender otherwise.
fn resolved_sender_name(resolved: &ResolvedMessage) -> &str {
    resolved
        .context
        .stage
        .display
        .sender_name
        .as_deref()
        .unwrap_or(resolved.message.sender.display_name.as_str())
}

/// The full sender header text (no trailing colon, no badge): `sender` for a routed chat,
/// `👥 [group] sender` / `👤 contact` for the management-chat fallback. Used by the HTML card
/// renderer and the no-badge structured path.
fn sender_header(resolved: &ResolvedMessage) -> String {
    let (prefix, name) = sender_header_parts(resolved);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix} {name}")
    }
}

/// Render a link/card (shared article, music, etc.): the sender header, an
/// underlined title, the description, and a trailing clickable `via {source}` hyperlink, with the
/// url's web-page preview. Built from formatting ENTITIES (not HTML) so the sender's custom-emoji
/// avatar badge survives — grammers' HTML parser cannot carry custom emoji. A card with no URL
/// degrades to plain text under the header.
fn card_item(
    resolved: &ResolvedMessage,
    index: usize,
    card: &CardPart,
) -> RenderItem<TelegramRenderMessage> {
    let (mut content, mut entities) = build_card_content(resolved, card);
    let mut losses = Vec::new();

    // A pathological card (huge shared-article description) would be rejected wholesale at 4096
    // UTF-16 units. Trim the DESCRIPTION to fit first — the title and the trailing `via` link
    // (the card's only URL) must survive — and only if the frame itself is oversized fall back to
    // keeping the first window.
    if utf16_len(&content) > TELEGRAM_TEXT_LIMIT_UTF16 {
        if let Some(description) = card
            .description
            .as_deref()
            .filter(|description| !description.is_empty())
        {
            // frame = everything except the description text itself (header, title, via link,
            // and the joiners around the description).
            let frame_units = frame_less_description_units(resolved, card);
            let budget = TELEGRAM_TEXT_LIMIT_UTF16.saturating_sub(frame_units);
            if budget > 0 {
                let mut slim = card.clone();
                slim.description = Some(truncate_utf16(description, budget));
                (content, entities) = build_card_content(resolved, &slim);
                losses.push(RenderLoss {
                    source_part: Some(PartRef { index }),
                    reason: "card description truncated to the Telegram text limit".to_owned(),
                    fallback: vec![TextPart::plain(description)],
                });
            }
        }
        // Still over (a huge title or via label): keep the first window; the splitter clamps the
        // entities to it.
        if utf16_len(&content) > TELEGRAM_TEXT_LIMIT_UTF16 {
            let mut chunks = split_rendered_text(content, entities, TELEGRAM_TEXT_LIMIT_UTF16);
            if chunks.len() > 1 {
                let dropped: String = chunks
                    .split_off(1)
                    .into_iter()
                    .map(|(chunk, _)| chunk)
                    .collect::<Vec<_>>()
                    .join(" ");
                losses.push(RenderLoss {
                    source_part: Some(PartRef { index }),
                    reason: "card content truncated to the Telegram text limit".to_owned(),
                    fallback: vec![TextPart::plain(dropped)],
                });
            }
            (content, entities) = chunks.remove(0);
        }
    }

    let mut item = render_item(
        resolved,
        true,
        vec![PartRef { index }],
        TelegramRenderMessage {
            reply_to: reply_to(resolved, true),
            // `Html` is the card send path; despite the name it now carries plaintext + entities.
            target: TelegramRenderTarget::Html,
            content,
            entities,
        },
    );
    item.losses = losses;
    item
}

/// UTF-16 units of the card content minus its description text — used to derive the description's
/// budget exactly, whatever joiners the url/no-url branch adds around it.
fn frame_less_description_units(resolved: &ResolvedMessage, card: &CardPart) -> usize {
    let full = utf16_len(&build_card_content(resolved, card).0);
    let description_units = card
        .description
        .as_deref()
        .map(utf16_len)
        .unwrap_or_default();
    full - description_units
}

/// The card body shared by [`card_item`] and its truncating rebuild: sender header, underlined
/// title, description, trailing `via {source}` link (or the plain fallback without a URL).
fn build_card_content(
    resolved: &ResolvedMessage,
    card: &CardPart,
) -> (String, Vec<TelegramTextEntity>) {
    let mut content = String::new();
    let mut entities = Vec::new();
    push_sender_header(&mut content, &mut entities, resolved);

    let underline_or_link = |entities: &mut Vec<TelegramTextEntity>,
                             start: usize,
                             end: usize,
                             kind: TelegramTextEntityKind| {
        if end > start {
            entities.push(TelegramTextEntity {
                offset_utf16: start,
                length_utf16: end - start,
                kind,
            });
        }
    };

    match &card.url {
        Some(url) => {
            // `<u>title</u>\n\n{desc}\n\nvia {source→url}` — `source` falls back to the title.
            content.push('\n');
            let title_start = utf16_len(&content);
            content.push_str(&card.title);
            underline_or_link(
                &mut entities,
                title_start,
                utf16_len(&content),
                TelegramTextEntityKind::Underline,
            );

            if let Some(desc) = card.description.as_deref().filter(|desc| !desc.is_empty()) {
                content.push_str("\n\n");
                content.push_str(desc);
            }

            content.push_str("\n\nvia ");
            let via = card.source.as_deref().unwrap_or(&card.title);
            let via_start = utf16_len(&content);
            content.push_str(via);
            underline_or_link(
                &mut entities,
                via_start,
                utf16_len(&content),
                TelegramTextEntityKind::TextUrl { url: url.clone() },
            );
        }
        None => {
            content.push('\n');
            content.push_str(&card_fallback(card));
        }
    }

    (content, entities)
}

/// Append the sender header `{prefix}{badge}{name}:` to `content`, pushing its bold + custom-emoji
/// entities. The talker's custom-emoji avatar badge sits between the route prefix (`👥 [group]` /
/// `👤` / empty) and the talker name — `👥 [group]🙂 talker:` — never at the very front. A
/// management group header may additionally carry the GROUP's own avatar badge, rendered inside
/// the brackets right before the label — `👥 [🙂 group]🙂 talker:`. With no badge the whole
/// header is a single bold run; badges themselves are left unbolded. Shared by the
/// structured-text path and the card renderer so both position the badges identically.
fn push_sender_header(
    content: &mut String,
    entities: &mut Vec<TelegramTextEntity>,
    resolved: &ResolvedMessage,
) {
    let badge = match &resolved.context.stage.display.sender_badge {
        Some(SenderBadge::CustomEmoji { custom_emoji_id }) => Some(custom_emoji_id.clone()),
        _ => None,
    };
    let bold = |entities: &mut Vec<TelegramTextEntity>, start: usize, end: usize| {
        if end > start {
            entities.push(TelegramTextEntity {
                offset_utf16: start,
                length_utf16: end - start,
                kind: TelegramTextEntityKind::Bold,
            });
        }
    };
    let push_badge =
        |content: &mut String, entities: &mut Vec<TelegramTextEntity>, custom_emoji_id: String| {
            let placeholder = "🙂";
            let badge_offset = utf16_len(content);
            content.push_str(placeholder);
            entities.push(TelegramTextEntity {
                offset_utf16: badge_offset,
                length_utf16: utf16_len(placeholder),
                kind: TelegramTextEntityKind::CustomEmoji { custom_emoji_id },
            });
            content.push(' ');
        };
    // The GROUP's own avatar badge, present only on a management-chat group header — the one
    // surface where the chat itself (not a sender) is displayed.
    let group_badge = match &resolved.context.stage.display.management_header {
        Some(ManagementHeader::Group {
            badge: Some(SenderBadge::CustomEmoji { custom_emoji_id }),
            ..
        }) => Some(custom_emoji_id.clone()),
        _ => None,
    };
    // The start of the bold "name" run (incl. the route prefix in the no-badge case); the badged
    // cases bold their prefix pieces separately above and bold only the name from here.
    let bold_start = if let Some(group_emoji_id) = group_badge {
        // `👥 [🙂 label]{ 🙂}? name:` — the group badge sits inside the brackets right before
        // the label, mirroring how the sender badge sits right before the talker name. The
        // badges themselves stay unbolded, so the bracket bold splits into two runs.
        let Some(ManagementHeader::Group { label, .. }) =
            &resolved.context.stage.display.management_header
        else {
            unreachable!("group_badge is only extracted from a Group management header");
        };
        let bracket_start = utf16_len(content);
        content.push_str("👥 [");
        bold(entities, bracket_start, utf16_len(content));
        push_badge(content, entities, group_emoji_id);
        let label_start = utf16_len(content);
        content.push_str(label);
        content.push(']');
        bold(entities, label_start, utf16_len(content));
        content.push(' ');

        if let Some(custom_emoji_id) = badge {
            push_badge(content, entities, custom_emoji_id);
        }
        let name_start = utf16_len(content);
        content.push_str(resolved_sender_name(resolved));
        name_start
    } else {
        match badge {
            None => {
                let start = utf16_len(content);
                content.push_str(&sender_header(resolved));
                start
            }
            Some(custom_emoji_id) => {
                let (prefix, name) = sender_header_parts(resolved);
                let prefix_start = utf16_len(content);
                content.push_str(&prefix);
                bold(entities, prefix_start, utf16_len(content));
                push_badge(content, entities, custom_emoji_id);
                let name_start = utf16_len(content);
                content.push_str(&name);
                name_start
            }
        }
    };
    // Tail. Without a rename, the name and its colon are one bold run (unchanged output). With a
    // rename, the displayed name is bold, then the ORIGINAL name follows as a non-bold spoiler wrapped
    // in parens (`新名 (原名):`, the whole `(原名)` hidden until tapped — the parens set the original
    // apart from the new name once revealed), then the colon.
    match &resolved.context.stage.display.renamed_from {
        None => {
            content.push(':');
            bold(entities, bold_start, utf16_len(content));
        }
        Some(original) => {
            bold(entities, bold_start, utf16_len(content));
            content.push(' ');
            let spoiler_start = utf16_len(content);
            content.push('(');
            content.push_str(original);
            content.push(')');
            entities.push(TelegramTextEntity {
                offset_utf16: spoiler_start,
                length_utf16: utf16_len(content) - spoiler_start,
                kind: TelegramTextEntityKind::Spoiler,
            });
            let colon_start = utf16_len(content);
            content.push(':');
            bold(entities, colon_start, utf16_len(content));
        }
    }
}

fn with_sender_prefix(resolved: &ResolvedMessage, text: &str) -> (String, Vec<TelegramTextEntity>) {
    let mut entities = Vec::new();
    let mut content = String::new();
    push_sender_header(&mut content, &mut entities, resolved);
    // Single newline between the sender header and the body (`header:\nbody`).
    content.push('\n');
    let body_offset_utf16 = utf16_len(&content);
    content.push_str(text);
    if resolved.context.stage.display.body_spoiler && !text.is_empty() {
        entities.push(TelegramTextEntity {
            offset_utf16: body_offset_utf16,
            length_utf16: utf16_len(text),
            kind: TelegramTextEntityKind::Spoiler,
        });
    }

    (content, entities)
}

fn reply_to(
    resolved: &ResolvedMessage,
    primary: bool,
) -> Option<crate::domain::TelegramMessageRef> {
    if !primary {
        return None;
    }
    match &resolved.context.stage.reply_to {
        Some(ResolvedReply::Telegram(reply)) => Some(reply.clone()),
        _ => None,
    }
}

/// Split rendered `(content, entities)` into chunks of at most `limit` UTF-16 units, preferring a
/// newline and then any whitespace as the break point within each window (the separator char is
/// dropped), falling back to a hard cut at a char boundary — so a surrogate pair is never split.
/// Entities are clamped to each chunk and re-offset; one spanning a break is emitted in both
/// chunks (correct for spoiler/bold spans; a badge custom-emoji is a single char and cannot
/// straddle a char-boundary cut).
fn split_rendered_text(
    content: String,
    entities: Vec<TelegramTextEntity>,
    limit: usize,
) -> Vec<(String, Vec<TelegramTextEntity>)> {
    if utf16_len(&content) <= limit {
        return vec![(content, entities)];
    }

    // (start offset in the ORIGINAL content's UTF-16 index space, chunk text)
    let mut chunks: Vec<(usize, String)> = Vec::new();
    let mut consumed_utf16 = 0usize;
    let mut rest = content.as_str();
    while !rest.is_empty() {
        let mut units = 0usize;
        let mut hard_cut: Option<usize> = None;
        // Best separator seen inside the window: the byte index just PAST it, so the separator
        // stays inside the chunk (lossless — trailing whitespace at a message boundary is
        // harmless). Only separators in the SECOND HALF of the window qualify — breaking at an
        // early newline (e.g. the one right after the sender header) would emit a near-empty
        // chunk. A newline beats any later plain whitespace.
        let mut separator: Option<(usize, bool)> = None;
        for (byte_index, ch) in rest.char_indices() {
            let ch_units = ch.len_utf16();
            if units + ch_units > limit {
                hard_cut = Some(byte_index);
                break;
            }
            units += ch_units;
            if units < limit / 2 {
                continue;
            }
            if ch == '\n' {
                separator = Some((byte_index + ch.len_utf8(), true));
            } else if ch.is_whitespace() && !separator.is_some_and(|(_, is_newline)| is_newline) {
                separator = Some((byte_index + ch.len_utf8(), false));
            }
        }
        let Some(hard_cut) = hard_cut else {
            chunks.push((consumed_utf16, rest.to_owned()));
            break;
        };
        let chunk_end = match separator {
            Some((byte_end, _)) => byte_end,
            _ if hard_cut > 0 => hard_cut,
            // Pathological guard (a limit smaller than one char): take one char to make progress.
            _ => rest.chars().next().map(char::len_utf8).unwrap_or(1),
        };
        let chunk = &rest[..chunk_end];
        chunks.push((consumed_utf16, chunk.to_owned()));
        consumed_utf16 += utf16_len(chunk);
        rest = &rest[chunk_end..];
    }

    // A break can leave a chunk all-whitespace (the separator stays in the leading chunk; a tail
    // of pure whitespace then becomes its own chunk). Telegram rejects a whitespace-only message
    // outright (MESSAGE_EMPTY), so drop such chunks: had the whitespace stayed glued to the
    // previous message Telegram would trim it at display time anyway, and a whitespace-only chunk
    // cannot carry a custom-emoji entity (an emoji's text base is never whitespace). A fully
    // whitespace input keeps its chunks, failing the same way as a non-oversized all-whitespace
    // message. Filtering happens before the entity remap: each chunk keeps its own start offset
    // in the original index space, so dropping a sibling cannot skew the surviving chunks.
    let non_blank = |chunk: &str| chunk.chars().any(|ch| !ch.is_whitespace());
    if chunks.iter().any(|(_, chunk)| non_blank(chunk)) {
        chunks.retain(|(_, chunk)| non_blank(chunk));
    }

    chunks
        .into_iter()
        .map(|(start, chunk)| {
            let end = start + utf16_len(&chunk);
            let chunk_entities = entities
                .iter()
                .filter_map(|entity| {
                    let entity_start = entity.offset_utf16.max(start);
                    let entity_end = (entity.offset_utf16 + entity.length_utf16).min(end);
                    (entity_start < entity_end).then(|| TelegramTextEntity {
                        offset_utf16: entity_start - start,
                        length_utf16: entity_end - entity_start,
                        kind: entity.kind.clone(),
                    })
                })
                .collect();
            (chunk, chunk_entities)
        })
        .collect()
}

/// Truncate to at most `limit` UTF-16 units at a char boundary. When trimming, a `…` replaces the
/// tail WITHIN the limit, so the result never exceeds it.
pub(crate) fn truncate_utf16(value: &str, limit: usize) -> String {
    if utf16_len(value) <= limit {
        return value.to_owned();
    }
    let keep = limit.saturating_sub(1);
    let mut units = 0usize;
    let mut cut = 0usize;
    for (byte_index, ch) in value.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > keep {
            cut = byte_index;
            break;
        }
        units += ch_units;
    }
    format!("{}…", &value[..cut])
}

fn join_text_parts(parts: &[(usize, TextPart)]) -> String {
    parts
        .iter()
        .map(|(_, part)| part.text.as_str())
        .collect::<Vec<_>>()
        .join("")
}

fn join_caption(text: &str, caption: &[TextPart]) -> String {
    join_optional_text(text, &TextPart::concat_plain(caption))
}

fn join_optional_text(left: &str, right: &str) -> String {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => String::new(),
        (true, false) => right.to_owned(),
        (false, true) => left.to_owned(),
        (false, false) => format!("{left}\n{right}"),
    }
}

/// Removes duplicate part refs while preserving first-seen order.
fn dedup_part_refs(refs: &mut Vec<PartRef>) {
    let mut seen = std::collections::HashSet::new();
    refs.retain(|part_ref| seen.insert(*part_ref));
}

fn source_refs(parts: &[(usize, TextPart)]) -> Vec<PartRef> {
    parts
        .iter()
        .map(|(index, _)| PartRef { index: *index })
        .collect()
}

fn loss(index: usize, reason: impl Into<String>, fallback: String) -> RenderLoss {
    RenderLoss {
        source_part: Some(PartRef { index }),
        reason: reason.into(),
        fallback: vec![TextPart::plain(fallback)],
    }
}

fn card_fallback(card: &CardPart) -> String {
    match (&card.url, &card.description) {
        (Some(url), Some(description)) => format!("{}\n{}\n{}", card.title, description, url),
        (Some(url), None) => format!("{}\n{}", card.title, url),
        (None, Some(description)) => format!("{}\n{}", card.title, description),
        (None, None) => card.title.clone(),
    }
}

fn contact_fallback(contact: &ContactPart) -> String {
    join_optional_text(&contact.display_name, &contact.phones.join(", "))
}

/// How many forwarded items to expand inline before summarizing the remainder (a Telegram text
/// message is capped at 4096 chars, so an unbounded merged forward could be rejected).
const FORWARD_PREVIEW_LIMIT: usize = 10;

fn forward_fallback(forward: &ForwardPart) -> String {
    let title = forward.title.as_deref().unwrap_or("合并消息");
    let header = format!("[{title}]");
    if forward.items.is_empty() {
        return header;
    }

    // "[合并消息]" then one line per message as "{nickname} ({user_id}): {content}". The id
    // disambiguates senders whose nicknames collide (forwarded items frequently fall back to a
    // generic "QQ用户"). Each LINE is capped so one huge forwarded wall of text cannot balloon
    // the preview past the message limit (the line count is already bounded below).
    const FORWARD_PREVIEW_LINE_LIMIT_UTF16: usize = 300;
    let mut lines = vec![header];
    for item in forward.items.iter().take(FORWARD_PREVIEW_LIMIT) {
        let body = message_plain_fallback(item);
        let line = match remote_sender_id(&item.sender) {
            Some(id) => format!("{} ({id}): {body}", item.sender.display_name),
            None => format!("{}: {body}", item.sender.display_name),
        };
        lines.push(truncate_utf16(&line, FORWARD_PREVIEW_LINE_LIMIT_UTF16));
    }
    if forward.items.len() > FORWARD_PREVIEW_LIMIT {
        lines.push(format!(
            "还有 {} 条未展开",
            forward.items.len() - FORWARD_PREVIEW_LIMIT
        ));
    }
    lines.join("\n")
}

/// The sender's remote id (e.g. the QQ number) for forward-item attribution, when the sender is a
/// remote (QQ/WeChat) user.
fn remote_sender_id(sender: &crate::domain::Sender) -> Option<&str> {
    match &sender.identity {
        crate::domain::SenderIdentity::Remote(peer) => Some(peer.remote_id.as_str()),
        _ => None,
    }
}

fn message_plain_fallback(message: &crate::domain::BridgeMessage) -> String {
    let body = message
        .parts
        .iter()
        .map(part_plain_fallback)
        .collect::<Vec<_>>()
        .join("");
    // A forwarded item that itself replied to another message: a nested reply lands in `reply_to`
    // (not in `parts`), so surface it with a "[回复]" marker.
    let reply_marker = if message.reply_to.is_some() {
        "[回复]"
    } else {
        ""
    };
    let summary = format!("{reply_marker}{body}");
    if summary.is_empty() {
        "[空消息]".to_owned()
    } else {
        summary
    }
}

/// The inline placeholder for a media segment (`[图片]`, `[视频]`, …). QQ 图文混编 messages interleave
/// text and media; Telegram can't inline media inside a text run, so the placeholder marks where each
/// media sat in the original flow.
fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "[图片]",
        MediaKind::Animation => "[动图]",
        MediaKind::Video => "[视频]",
        MediaKind::Voice => "[语音]",
        MediaKind::Audio => "[音频]",
        MediaKind::File => "[文件]",
    }
}

fn part_plain_fallback(part: &MessagePart) -> String {
    match part {
        MessagePart::Text(text) => text.text.clone(),
        MessagePart::Media(media) => join_optional_text(
            media_kind_label(media.kind),
            &TextPart::concat_plain(&media.caption),
        ),
        MessagePart::Sticker(sticker) => sticker.alt.clone().unwrap_or_else(|| "[表情]".to_owned()),
        MessagePart::Location(location) => location
            .title
            .clone()
            .or(location.address.clone())
            .unwrap_or_else(|| "[位置]".to_owned()),
        MessagePart::Card(card) => card_fallback(card),
        MessagePart::Contact(contact) => contact_fallback(contact),
        MessagePart::Forward(forward) => forward_fallback(forward),
        MessagePart::Poll(poll) => poll_fallback(poll),
        MessagePart::Unsupported(unsupported) => unsupported_fallback(unsupported),
    }
}

fn poll_fallback(poll: &PollPart) -> String {
    let question = TextPart::concat_plain(&poll.question);
    let options = poll
        .options
        .iter()
        .map(|option| TextPart::concat_plain(option))
        .collect::<Vec<_>>()
        .join(" / ");
    join_optional_text(&question, &options)
}

fn unsupported_fallback(unsupported: &UnsupportedPart) -> String {
    let fallback = TextPart::concat_plain(&unsupported.fallback);
    if fallback.is_empty() {
        format!("[不支持的{}消息]", unsupported.label)
    } else {
        fallback
    }
}

/// Telegram measures every text length — message bodies, captions, entity offsets — in UTF-16 code
/// units, not bytes and not `char`s. Shared beyond this module so the control-panel builder budgets
/// its message the same way the renderer does.
pub(crate) fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use crate::domain::{
        BridgeDirection, BridgeMessage, CardPart, DeliveryTarget, DisplayContext, Endpoint,
        ForwardPart, ImType, IngestedMessage, ManagementHeader, MediaKind, MediaPart, MediaSource,
        MessageFlags, MessagePart, PartRef, PeerType, RemoteChatId, RemoteChatKey, RemotePeerKey,
        ResolvedReply, ResolvedStage, Sender, SenderBadge, SourceChat, SourceMessageRef,
        StickerPart, TelegramChatRef, TelegramDeliveryTarget, TelegramMediaInput,
        TelegramMessageRef, TelegramRenderTarget, TelegramTextEntityKind, TextPart,
        UnsupportedPart,
    };

    use super::TelegramRenderer;

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn message(parts: Vec<MessagePart>) -> BridgeMessage {
        let chat = remote_chat_key();
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        }
    }

    fn resolved(parts: Vec<MessagePart>) -> crate::domain::ResolvedMessage {
        IngestedMessage::new(BridgeDirection::RemoteToTelegram, message(parts)).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(7),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                }),
                reply_to: Some(ResolvedReply::Telegram(TelegramMessageRef {
                    chat: TelegramChatRef { chat_id: -100 },
                    msg_id: 900,
                })),
                display: DisplayContext {
                    sender_name: Some("Group Alice".to_owned()),
                    sender_badge: None,
                    body_spoiler: false,
                    management_header: None,
                    renamed_from: None,
                },
            },
        )
    }

    #[test]
    fn renders_text_with_sender_prefix_and_reply() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let item = &rendered.plan.items[0];
        assert_eq!(item.item_id.as_str(), "0");
        assert_eq!(item.target.content, "Group Alice:\nhello");
        assert_eq!(item.target.target, TelegramRenderTarget::Text);
        assert_eq!(item.target.reply_to.as_ref().unwrap().msg_id, 900);
    }

    #[test]
    fn renders_custom_emoji_sender_badge_entity() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.display.sender_badge = Some(SenderBadge::CustomEmoji {
            custom_emoji_id: "ce1".to_owned(),
        });

        let rendered = renderer.render(resolved).unwrap();

        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "🙂 Group Alice:\nhello");
        assert_eq!(message.entities.len(), 2);
        // [0] = the custom-emoji badge (offset 0), [1] = the bold sender header after it.
        assert_eq!(message.entities[0].offset_utf16, 0);
        assert_eq!(message.entities[0].length_utf16, 2);
        assert_eq!(
            message.entities[0].kind,
            TelegramTextEntityKind::CustomEmoji {
                custom_emoji_id: "ce1".to_owned()
            }
        );
        assert_eq!(message.entities[1].offset_utf16, super::utf16_len("🙂 "));
        assert_eq!(
            message.entities[1].length_utf16,
            super::utf16_len("Group Alice:")
        );
        assert_eq!(message.entities[1].kind, TelegramTextEntityKind::Bold);
    }

    #[test]
    fn renders_renamed_from_original_as_trailing_spoiler() {
        // A sender-rename rule overrode the name; the renderer shows `新名` then the ORIGINAL as a
        // spoiler wrapped in parens, then the colon: `新名 (原名):` (the whole `(原名)` hidden until
        // tapped; the parens set it apart from the new name once revealed).
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.sender_name = Some("客服".to_owned());
        resolved.context.stage.display.renamed_from = Some("老王".to_owned());

        let rendered = renderer.render(resolved).unwrap();
        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "客服 (老王):\nhi");

        // Bold over "客服", a Spoiler over "(老王)" (parens included), bold over ":".
        let bold_name = message
            .entities
            .iter()
            .find(|e| e.kind == TelegramTextEntityKind::Bold && e.offset_utf16 == 0)
            .expect("bold name run");
        assert_eq!(bold_name.length_utf16, super::utf16_len("客服"));
        let spoiler = message
            .entities
            .iter()
            .find(|e| e.kind == TelegramTextEntityKind::Spoiler)
            .expect("spoiler over the original name");
        assert_eq!(spoiler.offset_utf16, super::utf16_len("客服 "));
        assert_eq!(spoiler.length_utf16, super::utf16_len("(老王)"));
    }

    #[test]
    fn custom_emoji_badge_sits_before_talker_in_management_group_header() {
        // Regression: in a management-chat (no archive/link) group header, the avatar badge belongs
        // after the group label and right before the talker — "👥 [你猜]🙂 名:" — not at the very
        // front ("🙂 👥 [你猜] 名:").
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "你猜".to_owned(),
            badge: None,
        });
        resolved.context.stage.display.sender_badge = Some(SenderBadge::CustomEmoji {
            custom_emoji_id: "ce1".to_owned(),
        });

        let rendered = renderer.render(resolved).unwrap();
        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "👥 [你猜]🙂 Group Alice:\nhi");
        let badge = message
            .entities
            .iter()
            .find(|e| matches!(e.kind, TelegramTextEntityKind::CustomEmoji { .. }))
            .expect("a custom-emoji badge entity");
        assert_eq!(
            badge.offset_utf16,
            super::utf16_len("👥 [你猜]"),
            "the badge must sit immediately after the group label, before the talker",
        );
    }

    #[test]
    fn renders_group_badge_inside_management_header_brackets() {
        // A management group header carrying the GROUP's own custom-emoji avatar renders it inside
        // the brackets right before the label — "👥 [🙂 你猜]🙂 名:" — with both badges unbolded
        // and the bracket bold split around the group badge.
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "你猜".to_owned(),
            badge: Some(SenderBadge::CustomEmoji {
                custom_emoji_id: "group-ce".to_owned(),
            }),
        });
        resolved.context.stage.display.sender_badge = Some(SenderBadge::CustomEmoji {
            custom_emoji_id: "sender-ce".to_owned(),
        });

        let rendered = renderer.render(resolved).unwrap();
        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "👥 [🙂 你猜] 🙂 Group Alice:\nhi");

        let custom_emoji: Vec<_> = message
            .entities
            .iter()
            .filter_map(|e| match &e.kind {
                TelegramTextEntityKind::CustomEmoji { custom_emoji_id } => {
                    Some((custom_emoji_id.as_str(), e.offset_utf16))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            custom_emoji,
            vec![
                ("group-ce", super::utf16_len("👥 [")),
                ("sender-ce", super::utf16_len("👥 [🙂 你猜] ")),
            ],
            "group badge inside the brackets, sender badge before the talker",
        );

        let bolds: Vec<_> = message
            .entities
            .iter()
            .filter(|e| e.kind == TelegramTextEntityKind::Bold)
            .map(|e| (e.offset_utf16, e.length_utf16))
            .collect();
        assert_eq!(
            bolds,
            vec![
                (0, super::utf16_len("👥 [")),
                (super::utf16_len("👥 [🙂 "), super::utf16_len("你猜]")),
                (
                    super::utf16_len("👥 [🙂 你猜] 🙂 "),
                    super::utf16_len("Group Alice:")
                ),
            ],
            "bold runs split around the unbolded badges",
        );
    }

    #[test]
    fn renders_group_badge_without_sender_badge() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "你猜".to_owned(),
            badge: Some(SenderBadge::CustomEmoji {
                custom_emoji_id: "group-ce".to_owned(),
            }),
        });

        let rendered = renderer.render(resolved).unwrap();
        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "👥 [🙂 你猜] Group Alice:\nhi");
        let badge = message
            .entities
            .iter()
            .find(|e| matches!(e.kind, TelegramTextEntityKind::CustomEmoji { .. }))
            .expect("the group badge entity");
        assert_eq!(badge.offset_utf16, super::utf16_len("👥 ["));
    }

    #[test]
    fn renders_spoiler_body_without_hiding_sender_prefix() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.display.body_spoiler = true;

        let rendered = renderer.render(resolved).unwrap();

        let message = &rendered.plan.items[0].target;
        assert_eq!(message.content, "Group Alice:\nhello");
        assert_eq!(message.entities.len(), 2);
        // [0] = bold sender header, [1] = the body spoiler (the prefix stays visible).
        assert_eq!(message.entities[0].offset_utf16, 0);
        assert_eq!(
            message.entities[0].length_utf16,
            super::utf16_len("Group Alice:")
        );
        assert_eq!(message.entities[0].kind, TelegramTextEntityKind::Bold);
        assert_eq!(
            message.entities[1].offset_utf16,
            super::utf16_len("Group Alice:\n")
        );
        assert_eq!(message.entities[1].length_utf16, super::utf16_len("hello"));
        assert_eq!(message.entities[1].kind, TelegramTextEntityKind::Spoiler);
    }

    #[test]
    fn collapse_spoilers_image_media_not_just_text() {
        // A `collapse`d sender's image must be blurred too, not only its caption text. The render
        // target carries the spoiler flag through to the sender, which builds raw spoiler media.
        let renderer = TelegramRenderer;
        let image = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url("https://example.com/a.png".to_owned()),
            filename: None,
            mime: Some("image/png".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });
        let mut resolved = resolved(vec![image]);
        resolved.context.stage.display.body_spoiler = true;

        let rendered = renderer.render(resolved).unwrap();

        let spoiler = rendered
            .plan
            .items
            .iter()
            .find_map(|item| match &item.target.target {
                TelegramRenderTarget::Photo { spoiler, .. } => Some(*spoiler),
                _ => None,
            })
            .expect("an image renders to a Photo target");
        assert!(spoiler, "a collapsed sender's image must be spoiler'd");
    }

    #[test]
    fn renders_management_chat_group_header_with_group_name() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "我的群".to_owned(),
            badge: None,
        });

        let rendered = renderer.render(resolved).unwrap();

        assert_eq!(
            rendered.plan.items[0].target.content,
            "👥 [我的群] Group Alice:\nhello"
        );
    }

    #[test]
    fn renders_management_chat_group_header_without_group_name() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "42".to_owned(),
            badge: None,
        });

        let rendered = renderer.render(resolved).unwrap();

        assert_eq!(
            rendered.plan.items[0].target.content,
            "👥 [42] Group Alice:\nhello"
        );
    }

    #[test]
    fn renders_management_chat_private_header_with_contact_name() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Private {
            title: Some("Bob".to_owned()),
        });

        let rendered = renderer.render(resolved).unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "👤 Bob:\nhi");
    }

    #[test]
    fn renders_management_chat_private_header_falls_back_to_sender_without_name() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::text("hi")]);
        resolved.context.stage.display.management_header =
            Some(ManagementHeader::Private { title: None });

        let rendered = renderer.render(resolved).unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "👤 Group Alice:\nhi");
    }

    #[test]
    fn renders_card_with_url_as_entities_with_via_link() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                url: Some("http://mp.weixin.qq.com/s?a=1&b=2".to_owned()),
                title: "总投资约60亿！海南一高校新校区开工！".to_owned(),
                description: Some("活动详情".to_owned()),
                source: None,
                image: None,
            })]))
            .unwrap();

        let item = &rendered.plan.items[0];
        assert_eq!(item.target.target, super::TelegramRenderTarget::Html);
        // Plain text now (formatting is carried by entities, not HTML tags); source falls back to
        // the title for the `via` link.
        assert_eq!(
            item.target.content,
            "Group Alice:\n总投资约60亿！海南一高校新校区开工！\n\n活动详情\n\nvia 总投资约60亿！海南一高校新校区开工！"
        );
        assert!(
            item.target
                .entities
                .iter()
                .any(|e| e.kind == TelegramTextEntityKind::Underline),
            "the title must be underlined",
        );
        assert!(
            item.target.entities.iter().any(|e| matches!(
                &e.kind,
                TelegramTextEntityKind::TextUrl { url } if url == "http://mp.weixin.qq.com/s?a=1&b=2"
            )),
            "the via text must link to the card url",
        );
        assert!(item.losses.is_empty());
    }

    #[test]
    fn card_via_link_uses_source_and_does_not_double_via() {
        // Regression (QQ 小红书 share): the desc must NOT carry a baked-in "via", and the single
        // `via` line links the SOURCE (小红书), not the title. Previously the desc held "...\nvia
        // 小红书" AND the renderer appended a second "via <title>(url)".
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                url: Some("https://www.xiaohongshu.com/item/abc".to_owned()),
                title: "[分享]因为不同意女朋友约wt".to_owned(),
                description: Some("因为不同意女朋友约wt".to_owned()),
                source: Some("小红书".to_owned()),
                image: None,
            })]))
            .unwrap();

        assert_eq!(
            rendered.plan.items[0].target.content,
            "Group Alice:\n[分享]因为不同意女朋友约wt\n\n因为不同意女朋友约wt\n\nvia 小红书"
        );
        // A single `via` link over the source text "小红书", pointing at the article url.
        let via = rendered.plan.items[0]
            .target
            .entities
            .iter()
            .find_map(|e| match &e.kind {
                TelegramTextEntityKind::TextUrl { url } => Some((e.length_utf16, url.clone())),
                _ => None,
            })
            .expect("a text_url via entity");
        assert_eq!(via.1, "https://www.xiaohongshu.com/item/abc");
        assert_eq!(via.0, super::utf16_len("小红书"));
    }

    #[test]
    fn renders_card_without_url_as_plain_html_under_header() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                url: None,
                title: "标题".to_owned(),
                description: Some("说明".to_owned()),
                source: None,
                image: None,
            })]))
            .unwrap();

        let item = &rendered.plan.items[0];
        assert_eq!(item.target.target, super::TelegramRenderTarget::Html);
        assert_eq!(item.target.content, "Group Alice:\n标题\n说明");
    }

    #[test]
    fn card_renders_special_characters_literally_with_entities() {
        // Entity-based cards carry PLAIN text: special characters pass through literally (no HTML
        // escaping needed), and formatting/links ride in entities instead of tags.
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                url: Some("http://x/?a=1&b=2".to_owned()),
                title: "<b>x</b> & \"y\"".to_owned(),
                description: None,
                source: None,
                image: None,
            })]))
            .unwrap();

        let item = &rendered.plan.items[0];
        assert!(
            item.target.content.contains("<b>x</b> & \"y\""),
            "special characters must appear literally, not HTML-escaped",
        );
        assert!(item.target.entities.iter().any(|e| matches!(
            &e.kind,
            TelegramTextEntityKind::TextUrl { url } if url == "http://x/?a=1&b=2"
        )));
    }

    #[test]
    fn card_alone_carries_the_reply() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                url: Some("http://x/a".to_owned()),
                title: "t".to_owned(),
                description: None,
                source: None,
                image: None,
            })]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        assert!(rendered.plan.items[0].primary);
        assert!(rendered.plan.items[0].target.reply_to.is_some());
    }

    #[test]
    fn card_alongside_text_replies_only_once() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![
                MessagePart::text("看这个"),
                MessagePart::Card(CardPart {
                    url: Some("http://x/a".to_owned()),
                    title: "标题".to_owned(),
                    description: None,
                    source: None,
                    image: None,
                }),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        // The primary text item carries the reply...
        assert!(rendered.plan.items[0].primary);
        assert!(rendered.plan.items[0].target.reply_to.is_some());
        // ...the trailing card item must NOT reply again.
        assert!(!rendered.plan.items[1].primary);
        assert!(rendered.plan.items[1].target.reply_to.is_none());
    }

    #[test]
    fn renders_single_image_with_text_as_caption() {
        let renderer = TelegramRenderer;
        let image = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url("https://example.com/a.png".to_owned()),
            filename: None,
            mime: Some("image/png".to_owned()),
            caption: vec![TextPart::plain("image caption")],
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        let rendered = renderer
            .render(resolved(vec![MessagePart::text("hello"), image]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let item = &rendered.plan.items[0];
        assert_eq!(
            item.source_parts,
            vec![PartRef { index: 1 }, PartRef { index: 0 }]
        );
        assert_eq!(
            item.target.content,
            "Group Alice:\nhello[图片]\nimage caption"
        );
        assert_eq!(item.target.reply_to.as_ref().unwrap().msg_id, 900);
        assert!(matches!(
            item.target.target,
            TelegramRenderTarget::Photo {
                caption: Some(_),
                ..
            }
        ));
        // A lone image is a plain photo, never an album.
        assert!(item.album_group.is_none());
    }

    #[test]
    fn renders_animation_as_animated_document_with_inline_placeholder() {
        let renderer = TelegramRenderer;
        let animation = MessagePart::Media(MediaPart {
            kind: MediaKind::Animation,
            source: MediaSource::Bytes {
                bytes: b"GIF89a fake animated".to_vec(),
            },
            filename: Some("image.gif".to_owned()),
            mime: Some("image/gif".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        let rendered = renderer
            .render(resolved(vec![MessagePart::text("hi"), animation]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let item = &rendered.plan.items[0];
        assert_eq!(item.target.content, "Group Alice:\nhi[动图]");
        let TelegramRenderTarget::Document {
            filename, animated, ..
        } = &item.target.target
        else {
            panic!("expected a document target, got {:?}", item.target.target);
        };
        assert!(*animated, "animation must render as an ANIMATED document");
        assert_eq!(filename.as_deref(), Some("image.gif"));
        assert!(item.album_group.is_none());
    }

    #[test]
    fn animation_between_images_breaks_the_album_but_keeps_source_order() {
        // [image, animation, image]: an animation cannot ride in a photo album, so it breaks the
        // run exactly like a video would — individual sends in source order, no album group.
        // [image, image, animation, image, image]: the two flanking pairs each stay an album.
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let animation = || {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Animation,
                source: MediaSource::Bytes {
                    bytes: b"GIF89a fake animated".to_vec(),
                },
                filename: Some("image.gif".to_owned()),
                mime: Some("image/gif".to_owned()),
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };

        let rendered = renderer
            .render(resolved(vec![
                image("https://example.com/a.png"),
                animation(),
                image("https://example.com/b.png"),
            ]))
            .unwrap();
        let kinds: Vec<_> = rendered
            .plan
            .items
            .iter()
            .map(|item| match &item.target.target {
                TelegramRenderTarget::Photo { .. } => "photo",
                TelegramRenderTarget::Document { animated: true, .. } => "animation",
                other => panic!("unexpected target {other:?}"),
            })
            .collect();
        assert_eq!(kinds, vec!["photo", "animation", "photo"]);
        assert!(
            rendered
                .plan
                .items
                .iter()
                .all(|item| item.album_group.is_none()),
            "a broken run must not album"
        );

        let rendered = renderer
            .render(resolved(vec![
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
                animation(),
                image("https://example.com/c.png"),
                image("https://example.com/d.png"),
            ]))
            .unwrap();
        let groups: Vec<_> = rendered
            .plan
            .items
            .iter()
            .map(|item| item.album_group)
            .collect();
        assert_eq!(groups.len(), 5);
        assert!(groups[0].is_some() && groups[0] == groups[1]);
        assert!(groups[3].is_some() && groups[3] == groups[4]);
        assert!(groups[2].is_none());
        assert_ne!(groups[0], groups[3], "flanking albums are separate groups");
    }

    #[test]
    fn renders_multiple_images_as_multiple_items_with_reply_only_on_first() {
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };

        let rendered = renderer
            .render(resolved(vec![
                MessagePart::text("album text"),
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        assert_eq!(rendered.plan.items[0].item_id.as_str(), "0");
        assert_eq!(rendered.plan.items[1].item_id.as_str(), "1");
        assert!(rendered.plan.items[0].primary);
        assert!(!rendered.plan.items[1].primary);
        assert!(rendered.plan.items[0].target.reply_to.is_some());
        assert!(rendered.plan.items[1].target.reply_to.is_none());
        assert_eq!(
            rendered.plan.items[0].target.content,
            "Group Alice:\nalbum text[图片][图片]"
        );
        assert_eq!(rendered.plan.items[1].target.content, "");
        // Both images carry the same album group, so the deliverer batches them into one media
        // group; the caption + reply still ride on the first item only.
        let group = rendered.plan.items[0].album_group;
        assert!(group.is_some());
        assert_eq!(rendered.plan.items[1].album_group, group);
    }

    #[test]
    fn splits_text_beyond_the_telegram_limit_into_multiple_messages() {
        // A Telegram text message caps at 4096 UTF-16 units; overflow used to be sent as-is and
        // rejected wholesale (silent message loss). The renderer now splits into multiple Text
        // items: header + reply on the first only, every chunk within the limit, no content lost.
        let renderer = TelegramRenderer;
        let long = "字".repeat(5000);
        let mut resolved = resolved(vec![MessagePart::text(&long)]);
        resolved.context.stage.display.body_spoiler = true;

        let rendered = renderer.render(resolved).unwrap();

        assert!(rendered.plan.items.len() >= 2, "5000 units must split");
        let mut total_body_chars = 0usize;
        for (position, item) in rendered.plan.items.iter().enumerate() {
            assert!(super::utf16_len(&item.target.content) <= 4096);
            assert_eq!(item.target.target, TelegramRenderTarget::Text);
            if position == 0 {
                assert!(item.target.content.starts_with("Group Alice:\n"));
                assert!(item.target.reply_to.is_some());
            } else {
                assert!(item.target.reply_to.is_none());
                assert!(!item.target.content.starts_with("Group Alice"));
            }
            // The collapse spoiler covers the body of EVERY chunk, not just the first.
            assert!(
                item.target
                    .entities
                    .iter()
                    .any(|entity| entity.kind == TelegramTextEntityKind::Spoiler),
                "chunk {position} lost its spoiler"
            );
            total_body_chars += item.target.content.matches('字').count();
        }
        assert_eq!(
            total_body_chars, 5000,
            "no content may be lost by the split"
        );
    }

    #[test]
    fn text_at_the_limit_is_not_split() {
        let renderer = TelegramRenderer;
        // header "Group Alice:\n" = 13 units; body fills exactly up to 4096.
        let body_units = 4096 - super::utf16_len("Group Alice:\n");
        let rendered = renderer
            .render(resolved(vec![MessagePart::text("a".repeat(body_units))]))
            .unwrap();
        assert_eq!(rendered.plan.items.len(), 1);
        assert_eq!(
            super::utf16_len(&rendered.plan.items[0].target.content),
            4096
        );
    }

    #[test]
    fn split_never_cuts_inside_a_surrogate_pair() {
        let renderer = TelegramRenderer;
        // Each emoji is one char of TWO UTF-16 units: an odd-unit window would tempt a mid-pair
        // cut, which must never happen (chunks stay valid strings, every emoji intact).
        let long = "😀".repeat(2500);
        let rendered = renderer
            .render(resolved(vec![MessagePart::text(&long)]))
            .unwrap();

        assert!(rendered.plan.items.len() >= 2);
        let total: usize = rendered
            .plan
            .items
            .iter()
            .map(|item| item.target.content.matches('😀').count())
            .sum();
        assert_eq!(total, 2500);
        for item in &rendered.plan.items {
            assert!(super::utf16_len(&item.target.content) <= 4096);
        }
    }

    #[test]
    fn caption_overflow_moves_the_body_to_a_leading_text_message() {
        // A media caption caps at 1024 UTF-16 units. Overflow moves the WHOLE body (with header +
        // reply) to a leading text message — docs/rendering-rules.md's "超出 caption 能力时单独发文本"
        // — and the media follow caption-less with their album grouping intact.
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let long = "字".repeat(2000);
        let rendered = renderer
            .render(resolved(vec![
                MessagePart::text(&long),
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
            ]))
            .unwrap();

        let first = &rendered.plan.items[0];
        assert_eq!(first.target.target, TelegramRenderTarget::Text);
        assert!(first.primary);
        assert!(first.target.reply_to.is_some());
        assert!(first.target.content.starts_with("Group Alice:\n"));

        let photos: Vec<_> = rendered
            .plan
            .items
            .iter()
            .filter(|item| matches!(item.target.target, TelegramRenderTarget::Photo { .. }))
            .collect();
        assert_eq!(photos.len(), 2);
        for photo in &photos {
            let TelegramRenderTarget::Photo { caption, .. } = &photo.target.target else {
                unreachable!();
            };
            assert!(
                caption.is_none(),
                "overflowed captions must not ride the media"
            );
            assert!(photo.album_group.is_some(), "album grouping must survive");
        }
        assert_eq!(photos[0].album_group, photos[1].album_group);
    }

    #[test]
    fn non_first_media_caption_overflow_trails_after_the_run() {
        // A non-first media's own oversized caption moves to a text item AFTER the whole media
        // run — inserting it mid-run would split the album into separate sends.
        let renderer = TelegramRenderer;
        let image_with_caption = |url: &str, caption: Vec<TextPart>| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption,
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let long = "字".repeat(2000);
        let rendered = renderer
            .render(resolved(vec![
                image_with_caption("https://example.com/a.png", Vec::new()),
                image_with_caption("https://example.com/b.png", vec![TextPart::plain(&long)]),
            ]))
            .unwrap();

        let kinds: Vec<_> = rendered
            .plan
            .items
            .iter()
            .map(|item| match &item.target.target {
                TelegramRenderTarget::Photo { .. } => "photo",
                TelegramRenderTarget::Text => "text",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["photo", "photo", "text"],
            "the oversized caption trails the run, keeping the album consecutive"
        );
        assert!(
            rendered.plan.items[2].target.content.contains('字'),
            "the trailing text carries the caption content"
        );
        assert_eq!(
            rendered.plan.items[0].album_group,
            rendered.plan.items[1].album_group
        );
        assert!(rendered.plan.items[0].album_group.is_some());
    }

    #[test]
    fn oversized_card_is_truncated_with_a_recorded_loss() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Card(CardPart {
                title: "标题".to_owned(),
                description: Some("详".repeat(6000)),
                url: Some("https://example.com/article".to_owned()),
                source: Some("Example".to_owned()),
                image: None,
            })]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let item = &rendered.plan.items[0];
        assert!(super::utf16_len(&item.target.content) <= 4096);
        assert!(
            item.losses
                .iter()
                .any(|loss| loss.reason.contains("truncat")),
            "the dropped tail must be recorded as a render loss"
        );
        // The DESCRIPTION is what gets trimmed: the trailing `via` link — the card's only URL —
        // must survive the truncation.
        assert!(
            item.target.entities.iter().any(
                |entity| matches!(&entity.kind, TelegramTextEntityKind::TextUrl { url }
                    if url == "https://example.com/article")
            ),
            "the via link must survive description truncation"
        );
        assert!(item.target.content.contains("via Example"));
        for entity in &item.target.entities {
            assert!(
                entity.offset_utf16 + entity.length_utf16 <= super::utf16_len(&item.target.content),
                "entities must be clamped to the truncated content"
            );
        }
    }

    #[test]
    fn split_preserves_every_character_including_separators() {
        // The split breaks at newlines, but the separator must stay INSIDE a chunk — dropping it
        // would silently alter the relayed text.
        let renderer = TelegramRenderer;
        let body = format!("{}\n", "词".repeat(50)).repeat(100); // 5100 units incl. newlines
        let rendered = renderer
            .render(resolved(vec![MessagePart::text(&body)]))
            .unwrap();

        assert!(rendered.plan.items.len() >= 2);
        let mut reassembled = String::new();
        for (position, item) in rendered.plan.items.iter().enumerate() {
            let content = item.target.content.as_str();
            reassembled.push_str(if position == 0 {
                content
                    .strip_prefix("Group Alice:\n")
                    .expect("first chunk carries the header")
            } else {
                content
            });
        }
        assert_eq!(
            reassembled, body,
            "reassembled chunks must equal the original body exactly"
        );
    }

    #[test]
    fn forward_preview_lines_are_capped() {
        // One huge forwarded item must not balloon the preview: each line is capped (the total is
        // already bounded by FORWARD_PREVIEW_LIMIT).
        let renderer = TelegramRenderer;
        let huge = "转".repeat(2000);
        let rendered = renderer
            .render(resolved(vec![MessagePart::Forward(ForwardPart {
                source_id: Some("fwd".to_owned()),
                title: Some("合并消息".to_owned()),
                items: vec![message(vec![MessagePart::text(&huge)])],
            })]))
            .unwrap();

        let content = &rendered.plan.items[0].target.content;
        for line in content.lines() {
            assert!(
                super::utf16_len(line) <= 300,
                "preview lines must be capped at 300 units, got {}",
                super::utf16_len(line)
            );
        }
    }

    #[test]
    fn keeps_inline_image_placeholders_in_interleaved_text() {
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };

        // QQ 图文混编: text, image, text, image, image — the placeholders must mark each image's
        // spot in the narrative, and there are as many `[图片]` as album members.
        let rendered = renderer
            .render(resolved(vec![
                MessagePart::text("有没有大佬解释下这是为啥"),
                image("https://example.com/a.png"),
                MessagePart::text("就下午传的那个"),
                image("https://example.com/b.png"),
                image("https://example.com/c.png"),
            ]))
            .unwrap();

        assert_eq!(
            rendered.plan.items[0].target.content,
            "Group Alice:\n有没有大佬解释下这是为啥[图片]就下午传的那个[图片][图片]"
        );
        // Three image items, all in one album, captions only on the first.
        let album_items: Vec<_> = rendered
            .plan
            .items
            .iter()
            .filter(|item| item.album_group.is_some())
            .collect();
        assert_eq!(album_items.len(), 3);
        assert_eq!(rendered.plan.items[1].target.content, "");
        assert_eq!(rendered.plan.items[2].target.content, "");
    }

    #[test]
    fn lone_image_has_no_placeholder() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url("https://example.com/a.png".to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })]))
            .unwrap();

        // A single lone image is the photo itself — just the sender header, no redundant `[图片]`.
        assert_eq!(rendered.plan.items.len(), 1);
        assert_eq!(rendered.plan.items[0].target.content, "Group Alice:\n");
    }

    #[test]
    fn does_not_album_a_single_image_among_other_media() {
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let video = MessagePart::Media(MediaPart {
            kind: MediaKind::Video,
            source: MediaSource::Url("https://example.com/v.mp4".to_owned()),
            filename: Some("v.mp4".to_owned()),
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });

        // image, video, image: the video breaks the run, so neither lone image is albumed.
        let rendered = renderer
            .render(resolved(vec![
                image("https://example.com/a.png"),
                video,
                image("https://example.com/b.png"),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 3);
        assert!(
            rendered
                .plan
                .items
                .iter()
                .all(|item| item.album_group.is_none())
        );
    }

    #[test]
    fn albums_only_genuine_images_not_coexisting_stickers() {
        let renderer = TelegramRenderer;
        let image = |url: &str| {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source: MediaSource::Url(url.to_owned()),
                filename: None,
                mime: None,
                caption: Vec::new(),
                size: None,
                duration_ms: None,
                dimensions: None,
            })
        };
        let sticker = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/s.webp".to_owned()),
            alt: Some("😀".to_owned()),
            mime: Some("image/webp".to_owned()),
            platform_id: None,
            size: None,
        });

        let rendered = renderer
            .render(resolved(vec![
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
                sticker,
            ]))
            .unwrap();

        // Two images form an album; the sticker is rendered as its own Photo item (its webp bytes
        // get rerouted to a sticker document at send time) and must stay out of the album.
        let images: Vec<_> = rendered
            .plan
            .items
            .iter()
            .filter(|item| item.album_group.is_some())
            .collect();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].album_group, images[1].album_group);
        let sticker_item = rendered.plan.items.last().unwrap();
        assert!(sticker_item.album_group.is_none());
    }

    /// RIFF/WEBP magic followed by junk — enough for the sniffer, not a real image.
    const WEBP_BYTES: &[u8] = b"RIFF\0\0\0\0WEBPjunk";
    /// EBML magic (WEBM/MKV) followed by junk.
    const WEBM_BYTES: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3, 0x00, 0x00];

    fn url_image(url: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url(url.to_owned()),
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    fn bytes_image(bytes: &[u8]) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Bytes {
                bytes: bytes.to_vec(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    fn photo_source(item: &crate::domain::RenderItem<super::TelegramRenderMessage>) -> MediaSource {
        match &item.target.target {
            TelegramRenderTarget::Photo {
                media: TelegramMediaInput::Source(source),
                ..
            } => source.clone(),
            other => panic!("expected a photo item, got {other:?}"),
        }
    }

    #[test]
    fn webp_bytes_member_breaks_album_run_into_singles() {
        // The sender reroutes WEBP bytes to a set-less sticker document, which cannot ride in a
        // photo album — grouping it would make the sender pull it out and send it early, visibly
        // reordering the chat. The member must break the run at render time instead; both
        // resulting one-image runs degrade to individual photos, in source order.
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![
                url_image("https://example.com/a.png"),
                bytes_image(WEBP_BYTES),
                url_image("https://example.com/b.png"),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 3);
        assert!(
            rendered
                .plan
                .items
                .iter()
                .all(|item| item.album_group.is_none())
        );
        assert_eq!(
            photo_source(&rendered.plan.items[0]),
            MediaSource::Url("https://example.com/a.png".to_owned())
        );
        assert!(matches!(
            photo_source(&rendered.plan.items[1]),
            MediaSource::Bytes { .. }
        ));
        assert_eq!(
            photo_source(&rendered.plan.items[2]),
            MediaSource::Url("https://example.com/b.png".to_owned())
        );
    }

    #[test]
    fn trailing_webp_bytes_member_stays_out_of_album() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![
                url_image("https://example.com/a.png"),
                url_image("https://example.com/b.png"),
                bytes_image(WEBP_BYTES),
            ]))
            .unwrap();

        // The two leading images still album together; the webp member follows individually.
        assert_eq!(rendered.plan.items.len(), 3);
        assert!(rendered.plan.items[0].album_group.is_some());
        assert_eq!(
            rendered.plan.items[0].album_group,
            rendered.plan.items[1].album_group
        );
        assert!(rendered.plan.items[2].album_group.is_none());
        assert!(matches!(
            photo_source(&rendered.plan.items[2]),
            MediaSource::Bytes { .. }
        ));
    }

    #[test]
    fn all_sticker_container_bytes_members_send_individually() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![
                bytes_image(WEBP_BYTES),
                bytes_image(WEBM_BYTES),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        assert!(
            rendered
                .plan
                .items
                .iter()
                .all(|item| item.album_group.is_none())
        );
    }

    #[test]
    fn url_members_are_not_sniffed_and_still_album() {
        // Sniffing applies to Bytes only: album_photo_source never reroutes a Url member, so a
        // URL pointing at .webp is still uploaded as a photo and may album.
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![
                url_image("https://example.com/a.webp"),
                url_image("https://example.com/b.webp"),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        assert!(rendered.plan.items[0].album_group.is_some());
        assert_eq!(
            rendered.plan.items[0].album_group,
            rendered.plan.items[1].album_group
        );
    }

    #[test]
    fn renders_unsupported_part_as_visible_fallback_with_loss() {
        let renderer = TelegramRenderer;
        let rendered = renderer
            .render(resolved(vec![MessagePart::Unsupported(UnsupportedPart {
                label: "json card".to_owned(),
                fallback: vec![TextPart::plain("[不支持的卡片消息]")],
            })]))
            .unwrap();

        let item = &rendered.plan.items[0];
        assert_eq!(item.target.content, "Group Alice:\n[不支持的卡片消息]");
        assert_eq!(item.losses.len(), 1);
        assert_eq!(item.losses[0].source_part, Some(PartRef { index: 0 }));
    }

    #[test]
    fn renders_expanded_forward_as_readable_text_summary() {
        let renderer = TelegramRenderer;
        let forward_item = BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: remote_chat_key(),
                msg_id: "fwd-item-1".to_owned(),
            },
            chat: SourceChat::Remote(remote_chat_key()),
            sender: Sender::remote(RemotePeerKey::new(ImType::Qq, PeerType::User, "u2"), "Bob"),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text("nested hello")],
            flags: MessageFlags::default(),
        };

        let rendered = renderer
            .render(resolved(vec![MessagePart::Forward(ForwardPart {
                source_id: Some("fwd-1".to_owned()),
                title: Some("合并消息".to_owned()),
                items: vec![forward_item],
            })]))
            .unwrap();

        let item = &rendered.plan.items[0];
        // "[合并消息]" header then "{nickname} ({user_id}): {content}" per item.
        assert_eq!(
            item.target.content,
            "Group Alice:\n[合并消息]\nBob (u2): nested hello"
        );
        assert_eq!(item.losses[0].reason, "forward rendered as fallback text");
    }

    #[test]
    fn forward_item_with_a_reply_shows_a_reply_marker_and_user_id() {
        // Reproduces a real merged-forward line: a nested message that itself replied to another.
        let renderer = TelegramRenderer;
        let replied_item = BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: remote_chat_key(),
                msg_id: "fwd-item-2".to_owned(),
            },
            chat: SourceChat::Remote(remote_chat_key()),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "284840486"),
                "QQ用户",
            ),
            timestamp: 1,
            reply_to: Some(SourceMessageRef::Remote {
                chat: remote_chat_key(),
                msg_id: "earlier".to_owned(),
            }),
            thread: None,
            parts: vec![MessagePart::text("@/ ?")],
            flags: MessageFlags::default(),
        };

        let rendered = renderer
            .render(resolved(vec![MessagePart::Forward(ForwardPart {
                source_id: Some("fwd-1".to_owned()),
                title: Some("合并消息".to_owned()),
                items: vec![replied_item],
            })]))
            .unwrap();

        assert_eq!(
            rendered.plan.items[0].target.content,
            "Group Alice:\n[合并消息]\nQQ用户 (284840486): [回复]@/ ?"
        );
    }

    #[test]
    fn renders_sticker_as_photo_when_media_coexists() {
        let renderer = TelegramRenderer;
        let image = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url("https://example.com/a.png".to_owned()),
            filename: None,
            mime: Some("image/png".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });
        let sticker = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.gif".to_owned()),
            alt: Some("[ok]".to_owned()),
            mime: Some("image/gif".to_owned()),
            platform_id: None,
            size: None,
        });

        let rendered = renderer.render(resolved(vec![image, sticker])).unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        assert!(rendered.plan.items[0].primary);
        assert!(!rendered.plan.items[1].primary);
        assert!(rendered.plan.items[0].target.reply_to.is_some());
        assert!(rendered.plan.items[1].target.reply_to.is_none());
        assert!(matches!(
            rendered.plan.items[0].target.target,
            TelegramRenderTarget::Photo { .. }
        ));
        let TelegramRenderTarget::Photo { caption, .. } = &rendered.plan.items[1].target.target
        else {
            panic!("appended sticker must render as a Photo item");
        };
        assert_eq!(caption.as_deref(), Some("[ok]"));
        assert_eq!(rendered.plan.items[1].target.content, "[ok]");
        assert_eq!(
            rendered.plan.items[1].source_parts,
            vec![PartRef { index: 1 }]
        );
    }

    #[test]
    fn sticker_coexisting_with_media_truncates_an_oversized_alt() {
        // The alt is peer-controlled wire data (OneBot `summary`) with no length bound; over the
        // caption cap Telegram rejects the whole Photo send (MEDIA_CAPTION_TOO_LONG).
        let renderer = TelegramRenderer;
        let image = MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url("https://example.com/a.png".to_owned()),
            filename: None,
            mime: Some("image/png".to_owned()),
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        });
        let long_alt = "表".repeat(2000);
        let sticker = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.gif".to_owned()),
            alt: Some(long_alt.clone()),
            mime: Some("image/gif".to_owned()),
            platform_id: None,
            size: None,
        });

        let rendered = renderer.render(resolved(vec![image, sticker])).unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        let sticker_item = &rendered.plan.items[1];
        let TelegramRenderTarget::Photo { caption, .. } = &sticker_item.target.target else {
            panic!("the coexisting sticker must render as a Photo item");
        };
        let caption = caption
            .as_deref()
            .expect("the truncated alt still rides as the caption");
        assert!(
            super::utf16_len(caption) <= 1024,
            "the caption must fit the Telegram cap, got {} units",
            super::utf16_len(caption)
        );
        assert!(caption.ends_with('…'));
        assert_eq!(
            sticker_item.target.content, caption,
            "content must mirror the delivered caption"
        );
        assert!(
            sticker_item
                .losses
                .iter()
                .any(|loss| loss.reason.contains("truncat")
                    && loss.fallback.iter().any(|part| part.text == long_alt)),
            "the truncation must be recorded as a RenderLoss carrying the full alt",
        );
    }

    #[test]
    fn multi_sticker_caption_overflow_moves_the_body_to_a_leading_text_message() {
        // The multi-sticker (no genuine media) path shares render_media_items' relief valve: an
        // over-cap body leads as its own text message (with header + reply), and the first
        // sticker follows caption-less.
        let renderer = TelegramRenderer;
        let sticker = |url: &str| {
            MessagePart::Sticker(StickerPart {
                source: MediaSource::Url(url.to_owned()),
                alt: Some("[ok]".to_owned()),
                mime: Some("image/webp".to_owned()),
                platform_id: None,
                size: None,
            })
        };
        let long = "字".repeat(2000);
        let rendered = renderer
            .render(resolved(vec![
                MessagePart::text(&long),
                sticker("https://example.com/a.webp"),
                sticker("https://example.com/b.webp"),
            ]))
            .unwrap();

        let first = &rendered.plan.items[0];
        assert_eq!(first.target.target, TelegramRenderTarget::Text);
        assert!(first.primary);
        assert!(
            first.target.reply_to.is_some(),
            "the reply must move to the leading text item"
        );
        assert!(first.target.content.starts_with("Group Alice:\n"));

        let photos: Vec<_> = rendered
            .plan
            .items
            .iter()
            .filter(|item| matches!(item.target.target, TelegramRenderTarget::Photo { .. }))
            .collect();
        assert_eq!(photos.len(), 2);
        let TelegramRenderTarget::Photo { caption, .. } = &photos[0].target.target else {
            unreachable!();
        };
        assert!(
            caption.is_none(),
            "the overflowed body must not ride the first sticker"
        );
        assert!(
            photos.iter().all(|photo| photo.target.reply_to.is_none()),
            "sticker photos follow bare once the leading text carries the reply"
        );
    }

    #[test]
    fn non_first_sticker_oversized_alt_is_truncated_with_a_recorded_loss() {
        // A non-first sticker's alt is metadata rather than body: over the caption cap it is
        // truncated in place (no spilled text item), and the drop is recorded as a RenderLoss.
        let renderer = TelegramRenderer;
        let sticker = |url: &str, alt: String| {
            MessagePart::Sticker(StickerPart {
                source: MediaSource::Url(url.to_owned()),
                alt: Some(alt),
                mime: Some("image/webp".to_owned()),
                platform_id: None,
                size: None,
            })
        };
        let long_alt = "表".repeat(2000);
        let rendered = renderer
            .render(resolved(vec![
                sticker("https://example.com/a.webp", "[ok]".to_owned()),
                sticker("https://example.com/b.webp", long_alt.clone()),
            ]))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 2);
        let second = &rendered.plan.items[1];
        let TelegramRenderTarget::Photo { caption, .. } = &second.target.target else {
            panic!("a non-first sticker must render as a Photo item");
        };
        let caption = caption
            .as_deref()
            .expect("the truncated alt still rides as the caption");
        assert!(
            super::utf16_len(caption) <= 1024,
            "the caption must fit the Telegram cap, got {} units",
            super::utf16_len(caption)
        );
        assert!(caption.ends_with('…'));
        assert_eq!(
            second.target.content, caption,
            "content must mirror the delivered caption"
        );
        assert!(
            second
                .losses
                .iter()
                .any(|loss| loss.reason.contains("truncat")
                    && loss.fallback.iter().any(|part| part.text == long_alt)),
            "the truncation must be recorded as a RenderLoss carrying the full alt",
        );
    }

    #[test]
    fn split_drops_an_all_whitespace_trailing_chunk() {
        // The splitter keeps the separator in the leading chunk, so a body whose tail is all
        // whitespace can leave a whitespace-only remainder chunk. Telegram rejects such a send
        // outright (MESSAGE_EMPTY), so it must be dropped rather than burned on a doomed RPC.
        let renderer = TelegramRenderer;
        // header(13) + 3000 + newline + 1500 = 4514 units: the newline (past the window's half)
        // is the break point, leaving a rest of pure spaces.
        let body = format!("{}\n{}", "字".repeat(3000), " ".repeat(1500));
        let rendered = renderer
            .render(resolved(vec![MessagePart::text(&body)]))
            .unwrap();

        assert!(
            rendered.plan.items.iter().all(|item| item
                .target
                .content
                .chars()
                .any(|ch| !ch.is_whitespace())),
            "no rendered chunk may be whitespace-only",
        );
        assert_eq!(rendered.plan.items.len(), 1);
    }

    #[test]
    fn split_keeps_a_fully_whitespace_oversized_input_unfiltered() {
        // All-whitespace input has no deliverable chunk to salvage; it keeps its chunks so it
        // fails the same way as a non-oversized all-whitespace message.
        let chunks = super::split_rendered_text(" ".repeat(5000), Vec::new(), 4096);
        assert!(!chunks.is_empty());
        let total: usize = chunks
            .iter()
            .map(|(chunk, _)| super::utf16_len(chunk))
            .sum();
        assert_eq!(total, 5000);
    }

    #[test]
    fn renders_lone_sticker_as_native_sticker_with_header_button() {
        let renderer = TelegramRenderer;
        let sticker = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.webm".to_owned()),
            alt: Some("[ok]".to_owned()),
            mime: Some("video/webm".to_owned()),
            platform_id: None,
            size: None,
        });

        let rendered = renderer.render(resolved(vec![sticker])).unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let TelegramRenderTarget::Sticker { header_button, .. } =
            &rendered.plan.items[0].target.target
        else {
            panic!("a lone sticker must render as a native Sticker");
        };
        // Caption-less sticker → sender attribution rides in the inline-button label.
        assert_eq!(header_button.as_deref(), Some("Group Alice:"));
    }

    #[test]
    fn sticker_with_text_still_renders_as_native_sticker_with_button() {
        // Regression: a QQ message mixing text + one sticker must render as a native sticker with
        // the sender button, NOT downgrade to a captioned photo that loses the button. The co-text
        // is dropped but recorded as a RenderLoss.
        let renderer = TelegramRenderer;
        let text = MessagePart::text("看这个");
        let sticker = MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.webm".to_owned()),
            alt: Some("[ok]".to_owned()),
            mime: Some("video/webm".to_owned()),
            platform_id: None,
            size: None,
        });

        let rendered = renderer.render(resolved(vec![text, sticker])).unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        let TelegramRenderTarget::Sticker { header_button, .. } =
            &rendered.plan.items[0].target.target
        else {
            panic!("a text+sticker message must still render as a native Sticker");
        };
        assert_eq!(header_button.as_deref(), Some("Group Alice:"));
        // The dropped text is recorded as a loss (and both parts are tracked as sources).
        assert!(
            rendered.plan.items[0]
                .losses
                .iter()
                .any(|l| l.fallback.iter().any(|t| t.text == "看这个")),
            "the dropped co-text must be recorded as a RenderLoss",
        );
        assert!(
            rendered.plan.items[0]
                .source_parts
                .contains(&PartRef { index: 0 }),
            "the text part must be tracked as a source of the sticker item",
        );
    }

    #[test]
    fn lone_sticker_header_button_uses_management_header() {
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.webm".to_owned()),
            alt: None,
            mime: Some("video/webm".to_owned()),
            platform_id: None,
            size: None,
        })]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "我的群".to_owned(),
            badge: None,
        });

        let rendered = renderer.render(resolved).unwrap();
        let TelegramRenderTarget::Sticker { header_button, .. } =
            &rendered.plan.items[0].target.target
        else {
            panic!("a lone sticker must render as a native Sticker");
        };
        assert_eq!(header_button.as_deref(), Some("👥 [我的群] Group Alice:"));
    }

    #[test]
    fn lone_sticker_header_button_ignores_the_group_badge() {
        // An inline button label cannot carry message entities, so the group's custom-emoji
        // badge is deliberately absent from the button face (same take as the sender badge):
        // the label reads exactly as in the no-badge case.
        let renderer = TelegramRenderer;
        let mut resolved = resolved(vec![MessagePart::Sticker(StickerPart {
            source: MediaSource::Url("https://example.com/mface.webm".to_owned()),
            alt: None,
            mime: Some("video/webm".to_owned()),
            platform_id: None,
            size: None,
        })]);
        resolved.context.stage.display.management_header = Some(ManagementHeader::Group {
            label: "我的群".to_owned(),
            badge: Some(SenderBadge::CustomEmoji {
                custom_emoji_id: "group-ce".to_owned(),
            }),
        });

        let rendered = renderer.render(resolved).unwrap();
        let TelegramRenderTarget::Sticker { header_button, .. } =
            &rendered.plan.items[0].target.target
        else {
            panic!("a lone sticker must render as a native Sticker");
        };
        assert_eq!(header_button.as_deref(), Some("👥 [我的群] Group Alice:"));
    }
}
