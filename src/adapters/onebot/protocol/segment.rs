use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::serde_ext::{deserialize_f64_number_or_string, deserialize_string_id};

pub type Message = Vec<MessageSegment>;

#[derive(Debug, Clone, PartialEq)]
pub enum MessageSegment {
    Text(TextSegment),
    Face(FaceSegment),
    MFace(MFaceSegment),
    Image(ImageSegment),
    Record(RecordSegment),
    Video(VideoSegment),
    File(FileSegment),
    At(AtSegment),
    Rps(EmptySegment),
    Dice(EmptySegment),
    Shake(EmptySegment),
    Poke(PokeSegment),
    Anonymous(EmptySegment),
    Reply(ReplySegment),
    Json(JsonSegment),
    Share(ShareSegment),
    Contact(ContactSegment),
    Location(LocationSegment),
    Music(MusicSegment),
    Forward(ForwardSegment),
    Node(NodeSegment),
    Xml(XmlSegment),
    Unknown(UnknownSegment),
}

impl MessageSegment {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextSegment {
            text: text.into(),
            extra: Map::new(),
        })
    }

    pub fn reply(id: impl Into<String>) -> Self {
        Self::Reply(ReplySegment { id: id.into() })
    }

    pub fn image(file: impl Into<String>) -> Self {
        Self::Image(ImageSegment {
            file: file.into(),
            name: None,
            url: None,
            summary: None,
            emoji_id: None,
            extra: Map::new(),
        })
    }

    pub fn segment_type(&self) -> &str {
        match self {
            Self::Text(_) => "text",
            Self::Face(_) => "face",
            Self::MFace(_) => "mface",
            Self::Image(_) => "image",
            Self::Record(_) => "record",
            Self::Video(_) => "video",
            Self::File(_) => "file",
            Self::At(_) => "at",
            Self::Rps(_) => "rps",
            Self::Dice(_) => "dice",
            Self::Shake(_) => "shake",
            Self::Poke(_) => "poke",
            Self::Anonymous(_) => "anonymous",
            Self::Reply(_) => "reply",
            Self::Json(_) => "json",
            Self::Share(_) => "share",
            Self::Contact(_) => "contact",
            Self::Location(_) => "location",
            Self::Music(_) => "music",
            Self::Forward(_) => "forward",
            Self::Node(_) => "node",
            Self::Xml(_) => "xml",
            Self::Unknown(segment) => segment.segment_type.as_str(),
        }
    }
}

impl<'de> Deserialize<'de> for MessageSegment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(decode_segment_envelope(Value::deserialize(deserializer)?))
    }
}

/// Sentinel `segment_type` for a segment whose ENVELOPE was unusable — not an object, or no usable
/// `type` key. The raw payload is preserved in `data` (a non-object under the `"raw"` key) for
/// diagnosis; downstream it renders as an unsupported-segment placeholder like any Unknown.
pub(crate) const MALFORMED_SEGMENT_TYPE: &str = "<malformed-segment>";

/// Tolerant decode of the `{type, data}` ENVELOPE itself, mirroring [`decode_segment`]'s guarantee
/// one level up: a segment whose envelope is malformed (an explicit `"data": null` — serde's
/// `#[serde(default)]` covers only a MISSING key, and Go-based peers marshal nil maps as null — a
/// numeric `type`, a non-object `data`, a missing `type`, or a non-object segment) degrades to
/// [`MessageSegment::Unknown`] instead of failing the whole message event's deserialization and
/// dropping every well-formed segment beside it. Note the round-trip caveat: a malformed envelope
/// re-serializes in the normalized `{type, data}` shape, not byte-identically.
fn decode_segment_envelope(value: Value) -> MessageSegment {
    let Value::Object(mut envelope) = value else {
        let mut data = Map::new();
        data.insert("raw".to_owned(), value);
        return MessageSegment::Unknown(UnknownSegment {
            segment_type: MALFORMED_SEGMENT_TYPE.to_owned(),
            data,
        });
    };
    let segment_type = match envelope.remove("type") {
        Some(Value::String(name)) => name,
        // Tolerate a numeric type id (e.g. `"type": 5`) by stringifying it; the string form then
        // matches a known name or falls through to Unknown as usual.
        Some(Value::Number(number)) => number.to_string(),
        other => {
            // Missing or wrong-shaped `type`: keep whatever was there so the WARN log can show it.
            if let Some(other) = other {
                envelope.insert("type".to_owned(), other);
            }
            return MessageSegment::Unknown(UnknownSegment {
                segment_type: MALFORMED_SEGMENT_TYPE.to_owned(),
                data: envelope,
            });
        }
    };
    let data = match envelope.remove("data") {
        Some(Value::Object(map)) => map,
        None | Some(Value::Null) => Map::new(),
        Some(raw) => {
            let mut data = Map::new();
            data.insert("raw".to_owned(), raw);
            return MessageSegment::Unknown(UnknownSegment { segment_type, data });
        }
    };
    decode_segment(RawSegment { segment_type, data })
}

/// Decode a raw `{type, data}` segment into its typed variant. A KNOWN type whose `data` payload is
/// malformed (a field of the wrong shape from a buggy or hostile OneBot peer) degrades to
/// [`MessageSegment::Unknown`] — mirroring the unknown-type fallback — instead of failing the whole
/// message event's deserialization and dropping every other segment with it. Data crossing this
/// external boundary is never trusted to be well-formed.
fn decode_segment(raw: RawSegment) -> MessageSegment {
    let RawSegment { segment_type, data } = raw;
    macro_rules! decode {
        ($variant:ident) => {
            match serde_json::from_value(Value::Object(data.clone())) {
                Ok(value) => MessageSegment::$variant(value),
                Err(_) => MessageSegment::Unknown(UnknownSegment { segment_type, data }),
            }
        };
    }
    match segment_type.as_str() {
        "text" => decode!(Text),
        "face" => decode!(Face),
        "mface" => decode!(MFace),
        "image" => decode!(Image),
        "record" => decode!(Record),
        "video" => decode!(Video),
        "file" => decode!(File),
        "at" => decode!(At),
        "rps" => decode!(Rps),
        "dice" => decode!(Dice),
        "shake" => decode!(Shake),
        "poke" => decode!(Poke),
        "anonymous" => decode!(Anonymous),
        "reply" => decode!(Reply),
        "json" => decode!(Json),
        "share" => decode!(Share),
        "contact" => decode!(Contact),
        "location" => decode!(Location),
        "music" => decode!(Music),
        "forward" => decode!(Forward),
        "node" => decode!(Node),
        "xml" => decode!(Xml),
        _ => MessageSegment::Unknown(UnknownSegment { segment_type, data }),
    }
}

/// Tolerant decode of the message FIELD itself, mirroring [`decode_segment_envelope`]'s guarantee
/// one level up: the supported inbound format stays the segment array, but the field's shape is
/// boundary data too. A peer configured for the legacy string post-format (go-cqhttp defaults to
/// it) sends the whole message as ONE CQ-code string — degrade it to a single Text segment
/// preserving the (CQ-unescaped) raw text, so `[CQ:...]` codes stay visible and point at the
/// peer's post-format configuration instead of dropping the whole event. `null` (a Go peer's nil
/// slice) decodes as an empty message — `"message": []` is already a legal state. Any other shape
/// degrades to a single [`MALFORMED_SEGMENT_TYPE`] segment preserving the raw payload.
pub(crate) fn deserialize_message<'de, D>(deserializer: D) -> Result<Message, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(decode_message(Value::deserialize(deserializer)?))
}

fn decode_message(value: Value) -> Message {
    match value {
        Value::Array(items) => items.into_iter().map(decode_segment_envelope).collect(),
        Value::String(raw) => vec![MessageSegment::text(unescape_cq_text(&raw))],
        Value::Null => Vec::new(),
        other => {
            let mut data = Map::new();
            data.insert("raw".to_owned(), other);
            vec![MessageSegment::Unknown(UnknownSegment {
                segment_type: MALFORMED_SEGMENT_TYPE.to_owned(),
                data,
            })]
        }
    }
}

/// Undo CQ text escaping (`&#91;` → `[`, `&#93;` → `]`, `&amp;` → `&`). `&amp;` MUST be replaced
/// last: `&amp;#91;` is the escaped form of the literal text `&#91;`, and unescaping `&amp;`
/// first would collapse it to `[`.
fn unescape_cq_text(raw: &str) -> String {
    raw.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&amp;", "&")
}

impl Serialize for MessageSegment {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Text(segment) => encode_segment("text", segment, serializer),
            Self::Face(segment) => encode_segment("face", segment, serializer),
            Self::MFace(segment) => encode_segment("mface", segment, serializer),
            Self::Image(segment) => encode_segment("image", segment, serializer),
            Self::Record(segment) => encode_segment("record", segment, serializer),
            Self::Video(segment) => encode_segment("video", segment, serializer),
            Self::File(segment) => encode_segment("file", segment, serializer),
            Self::At(segment) => encode_segment("at", segment, serializer),
            Self::Rps(segment) => encode_segment("rps", segment, serializer),
            Self::Dice(segment) => encode_segment("dice", segment, serializer),
            Self::Shake(segment) => encode_segment("shake", segment, serializer),
            Self::Poke(segment) => encode_segment("poke", segment, serializer),
            Self::Anonymous(segment) => encode_segment("anonymous", segment, serializer),
            Self::Reply(segment) => encode_segment("reply", segment, serializer),
            Self::Json(segment) => encode_segment("json", segment, serializer),
            Self::Share(segment) => encode_segment("share", segment, serializer),
            Self::Contact(segment) => encode_segment("contact", segment, serializer),
            Self::Location(segment) => encode_segment("location", segment, serializer),
            Self::Music(segment) => encode_segment("music", segment, serializer),
            Self::Forward(segment) => encode_segment("forward", segment, serializer),
            Self::Node(segment) => encode_segment("node", segment, serializer),
            Self::Xml(segment) => encode_segment("xml", segment, serializer),
            Self::Unknown(segment) => {
                let mut state = serializer.serialize_struct("MessageSegment", 2)?;
                state.serialize_field("type", &segment.segment_type)?;
                state.serialize_field("data", &segment.data)?;
                state.end()
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RawSegment {
    #[serde(rename = "type")]
    segment_type: String,
    #[serde(default)]
    data: Map<String, Value>,
}

fn encode_segment<S, T>(segment_type: &str, data: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
    T: Serialize,
{
    let mut state = serializer.serialize_struct("MessageSegment", 2)?;
    state.serialize_field("type", segment_type)?;
    state.serialize_field("data", data)?;
    state.end()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextSegment {
    pub text: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceSegment {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub id: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MFaceSegment {
    pub emoji_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSegment {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji_id: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordSegment {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoSegment {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileSegment {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtSegment {
    #[serde(rename = "qq", deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EmptySegment {
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PokeSegment {
    #[serde(rename = "type")]
    pub poke_type: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplySegment {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonSegment {
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShareSegment {
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContactSegment {
    #[serde(rename = "type")]
    pub contact_type: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub id: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocationSegment {
    // The OneBot v11 spec's own `location` example spells the coordinates as STRINGS; Go-based
    // peers send strings, NapCat sends numbers. A bare f64 rejects the string form and degrades
    // the whole segment to an Unknown placeholder, so accept both. Serialization stays a JSON
    // number (`deserialize_with` does not affect the Serialize derive).
    #[serde(deserialize_with = "deserialize_f64_number_or_string")]
    pub lat: f64,
    #[serde(deserialize_with = "deserialize_f64_number_or_string")]
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MusicSegment {
    #[serde(rename = "type")]
    pub music_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForwardSegment {
    // `id` (the forward resource id) is resolved via get_forward_msg. Accept string OR numeric ids,
    // and tolerate its absence — some NapCat builds send the forwarded messages inline (`content`)
    // with no id. Optional so the segment NEVER fails to parse and fall back to `Unknown`.
    #[serde(
        default,
        deserialize_with = "super::serde_ext::deserialize_optional_string_id"
    )]
    pub id: Option<String>,
    // Inline forwarded messages, kept as raw values: NapCat embeds message NODES here (shaped like
    // `{sender, message, time}` / `{type:"node", ...}`), NOT plain segments — typing this as
    // `Vec<MessageSegment>` made the whole forward fail to deserialize. Not consumed directly —
    // expansion goes through get_forward_msg; captured here so the embedded nodes are not silently
    // dropped during deserialize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<Value>>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSegment {
    #[serde(
        default,
        deserialize_with = "super::serde_ext::deserialize_optional_string_id"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::serde_ext::deserialize_optional_string_id"
    )]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<MessageSegment>>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XmlSegment {
    pub data: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnknownSegment {
    #[serde(rename = "type")]
    pub segment_type: String,
    pub data: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::{MALFORMED_SEGMENT_TYPE, MessageSegment, UnknownSegment};

    /// Helper struct that exercises `deserialize_message` via serde, mirroring the `message`
    /// field on event/action payloads.
    #[derive(Debug, Deserialize)]
    struct MessageHolder {
        #[serde(deserialize_with = "super::deserialize_message")]
        message: super::Message,
    }

    #[test]
    fn deserializes_known_segments_and_stringifies_ids() {
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            { "type": "reply", "data": { "id": 42 } },
            { "type": "at", "data": { "qq": 10001 } },
            { "type": "text", "data": { "text": "hello" } }
        ]))
        .unwrap();

        assert_eq!(segments[0], MessageSegment::reply("42"));
        let MessageSegment::At(at) = &segments[1] else {
            unreachable!();
        };
        assert_eq!(at.user_id, "10001");
        assert_eq!(segments[2], MessageSegment::text("hello"));
    }

    #[test]
    fn degrades_malformed_known_segment_to_unknown() {
        // A KNOWN type ("at") whose payload is the wrong shape (qq must be a string/number, not an
        // array) must NOT fail the whole message — it degrades to Unknown so the surrounding
        // segments still deserialize. (External OneBot peers are not trusted to be well-formed.)
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            { "type": "text", "data": { "text": "hi" } },
            { "type": "at", "data": { "qq": [1, 2] } },
            { "type": "text", "data": { "text": "bye" } }
        ]))
        .unwrap();

        assert_eq!(segments[0], MessageSegment::text("hi"));
        let MessageSegment::Unknown(UnknownSegment { segment_type, data }) = &segments[1] else {
            unreachable!("a malformed `at` segment should degrade to Unknown");
        };
        assert_eq!(segment_type.as_str(), "at");
        assert_eq!(data["qq"], json!([1, 2]));
        assert_eq!(segments[2], MessageSegment::text("bye"));
    }

    #[test]
    fn degrades_malformed_segment_envelope_to_unknown() {
        // The ENVELOPE itself is boundary data too: an explicit `"data": null` (Go peers marshal
        // nil maps as null; serde's #[serde(default)] covers only a MISSING key), a numeric
        // `type`, a wrong-shaped `data`, or a non-object segment must each degrade to Unknown
        // instead of failing the whole message event and dropping the good segments beside them.
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            { "type": "text", "data": { "text": "hi" } },
            { "type": "shake", "data": null },
            { "type": 5, "data": {} },
            { "type": "share", "data": "not-an-object" },
            { "data": { "text": "no type at all" } },
            "not even an object"
        ]))
        .unwrap();

        assert_eq!(segments[0], MessageSegment::text("hi"));
        // data:null on a known type decodes as an empty payload (shake carries no fields).
        assert_eq!(
            segments[1],
            MessageSegment::Shake(super::EmptySegment {
                extra: serde_json::Map::new()
            })
        );
        let MessageSegment::Unknown(numeric_type) = &segments[2] else {
            unreachable!("a numeric `type` should degrade to Unknown");
        };
        assert_eq!(numeric_type.segment_type, "5");
        let MessageSegment::Unknown(bad_data) = &segments[3] else {
            unreachable!("a non-object `data` should degrade to Unknown");
        };
        assert_eq!(bad_data.segment_type, "share");
        assert_eq!(bad_data.data["raw"], json!("not-an-object"));
        let MessageSegment::Unknown(no_type) = &segments[4] else {
            unreachable!("a missing `type` should degrade to Unknown");
        };
        assert_eq!(no_type.segment_type, MALFORMED_SEGMENT_TYPE);
        let MessageSegment::Unknown(not_object) = &segments[5] else {
            unreachable!("a non-object segment should degrade to Unknown");
        };
        assert_eq!(not_object.segment_type, MALFORMED_SEGMENT_TYPE);
        assert_eq!(not_object.data["raw"], json!("not even an object"));
    }

    #[test]
    fn preserves_unknown_segment_raw_data() {
        let segment: MessageSegment = serde_json::from_value(json!({
            "type": "mystery",
            "data": {
                "answer": 42,
                "nested": { "ok": true }
            }
        }))
        .unwrap();

        let MessageSegment::Unknown(UnknownSegment { segment_type, data }) = segment else {
            unreachable!();
        };
        assert_eq!(segment_type, "mystery");
        assert_eq!(data["answer"], json!(42));
        assert_eq!(data["nested"], json!({ "ok": true }));
    }

    #[test]
    fn deserializes_legacy_known_segments() {
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            { "type": "dice", "data": {} },
            { "type": "poke", "data": { "type": "poke", "id": 1, "name": "poke" } },
            { "type": "contact", "data": { "type": "qq", "id": 10001 } },
            { "type": "music", "data": { "type": "custom", "url": "https://example.com", "title": "song" } },
            { "type": "xml", "data": { "data": "<msg />" } },
            { "type": "node", "data": { "user_id": 10001, "nickname": "Alice", "content": [] } }
        ]))
        .unwrap();

        assert!(matches!(segments[0], MessageSegment::Dice(_)));
        let MessageSegment::Poke(poke) = &segments[1] else {
            unreachable!();
        };
        assert_eq!(poke.id, "1");
        let MessageSegment::Contact(contact) = &segments[2] else {
            unreachable!();
        };
        assert_eq!(contact.id, "10001");
        assert!(matches!(segments[3], MessageSegment::Music(_)));
        assert!(matches!(segments[4], MessageSegment::Xml(_)));
        let MessageSegment::Node(node) = &segments[5] else {
            unreachable!();
        };
        assert_eq!(node.user_id.as_deref(), Some("10001"));
    }

    #[test]
    fn decodes_forward_with_inline_content_to_forward_not_unknown() {
        // Regression: NapCat sends a forward with an `id` AND an inline `content` array of message
        // NODES (shaped `{sender, message, time}`, not segments). Typing `content` as
        // Vec<MessageSegment> made the whole segment fail to deserialize and fall back to
        // Unknown -> "[unsupported onebot segment:forward]". It must decode as a Forward carrying
        // the id (which drives get_forward_msg expansion).
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            {
                "type": "forward",
                "data": {
                    "id": "7491234567890",
                    "content": [
                        { "sender": { "user_id": 284840486, "nickname": "QQ用户" },
                          "message": [{ "type": "text", "data": { "text": "hi" } }],
                          "time": 1710000000 }
                    ]
                }
            }
        ]))
        .unwrap();

        let MessageSegment::Forward(forward) = &segments[0] else {
            panic!("a forward with inline content must decode as Forward, not Unknown");
        };
        assert_eq!(forward.id.as_deref(), Some("7491234567890"));
    }

    #[test]
    fn decodes_string_format_message_to_single_text_segment() {
        // A peer configured for the legacy string post-format (go-cqhttp's default) sends the
        // whole message as ONE CQ-code string. It must degrade to a single Text segment carrying
        // the unescaped raw text — `[CQ:...]` codes stay visible — instead of failing the event.
        let holder: MessageHolder = serde_json::from_value(json!({
            "message": "hi &#91;ok&#93; &amp; bye [CQ:image,file=a.jpg]"
        }))
        .unwrap();

        assert_eq!(
            holder.message,
            vec![MessageSegment::text("hi [ok] & bye [CQ:image,file=a.jpg]")]
        );
    }

    #[test]
    fn decodes_null_message_as_empty() {
        // Go peers marshal a nil slice as null; `"message": []` is already a legal empty state.
        let holder: MessageHolder = serde_json::from_value(json!({ "message": null })).unwrap();

        assert!(holder.message.is_empty());
    }

    #[test]
    fn degrades_wrong_shaped_message_to_single_malformed_segment() {
        for raw in [json!(42), json!({ "text": "hi" }), json!(true)] {
            let holder: MessageHolder =
                serde_json::from_value(json!({ "message": raw.clone() })).unwrap();

            assert_eq!(holder.message.len(), 1);
            let MessageSegment::Unknown(UnknownSegment { segment_type, data }) = &holder.message[0]
            else {
                panic!("a wrong-shaped message field must degrade to a malformed Unknown segment");
            };
            assert_eq!(segment_type.as_str(), MALFORMED_SEGMENT_TYPE);
            assert_eq!(data["raw"], raw);
        }
    }

    #[test]
    fn array_format_message_still_degrades_per_segment() {
        // The array branch must stay element-wise equivalent to the plain Vec<MessageSegment>
        // path: one bad segment degrades alone, its well-formed neighbours survive.
        let holder: MessageHolder = serde_json::from_value(json!({
            "message": [
                { "type": "text", "data": { "text": "hi" } },
                { "type": "at", "data": { "qq": [1, 2] } }
            ]
        }))
        .unwrap();

        assert_eq!(holder.message[0], MessageSegment::text("hi"));
        let MessageSegment::Unknown(unknown) = &holder.message[1] else {
            panic!("a malformed segment inside the array form must still degrade to Unknown");
        };
        assert_eq!(unknown.segment_type, "at");
    }

    #[test]
    fn unescapes_cq_text_with_amp_last() {
        // `&amp;` must be unescaped LAST: `&amp;#91;` is the escaped form of the literal text
        // `&#91;`, and unescaping `&amp;` first would collapse it to `[`.
        assert_eq!(super::unescape_cq_text("&amp;#91;"), "&#91;");
        assert_eq!(super::unescape_cq_text("&#91;"), "[");
        assert_eq!(super::unescape_cq_text("&#93;"), "]");
        assert_eq!(super::unescape_cq_text("a &amp; b"), "a & b");
    }

    #[test]
    fn decodes_location_with_string_or_number_coordinates() {
        // Regression: the OneBot v11 spec's own `location` example uses STRING coordinates; a
        // bare f64 field rejected them and degraded the whole segment to Unknown placeholder
        // text. Both spellings must decode; genuinely malformed coordinates still take the
        // Unknown fallback.
        let segments: Vec<MessageSegment> = serde_json::from_value(json!([
            { "type": "location", "data": { "lat": "39.8969426", "lon": "116.3109099", "title": "北京" } },
            { "type": "location", "data": { "lat": 31.23037, "lon": 121.4737 } },
            { "type": "location", "data": { "lat": "not-a-number", "lon": "116.0" } }
        ]))
        .unwrap();

        let MessageSegment::Location(spec_style) = &segments[0] else {
            panic!("string coordinates must decode as Location, not Unknown");
        };
        assert_eq!(spec_style.lat, 39.8969426);
        assert_eq!(spec_style.lon, 116.3109099);
        assert_eq!(spec_style.title.as_deref(), Some("北京"));
        let MessageSegment::Location(number_style) = &segments[1] else {
            panic!("number coordinates must keep decoding as Location");
        };
        assert_eq!(number_style.lat, 31.23037);
        assert_eq!(number_style.lon, 121.4737);
        let MessageSegment::Unknown(bad) = &segments[2] else {
            panic!("non-numeric coordinates must still degrade to Unknown");
        };
        assert_eq!(bad.segment_type, "location");
    }

    #[test]
    fn serializes_location_coordinates_as_numbers() {
        // Outbound stays a JSON number regardless of how tolerant the inbound decode is.
        let value = serde_json::to_value(MessageSegment::Location(super::LocationSegment {
            lat: 31.23037,
            lon: 121.4737,
            title: None,
            content: None,
            extra: serde_json::Map::new(),
        }))
        .unwrap();

        assert_eq!(
            value,
            json!({ "type": "location", "data": { "lat": 31.23037, "lon": 121.4737 } })
        );
    }

    #[test]
    fn serializes_segment_array_format() {
        let value = serde_json::to_value(vec![
            MessageSegment::reply("900"),
            MessageSegment::text("hello"),
            MessageSegment::image("file:///tmp/a.png"),
        ])
        .unwrap();

        assert_eq!(
            value,
            json!([
                { "type": "reply", "data": { "id": "900" } },
                { "type": "text", "data": { "text": "hello" } },
                { "type": "image", "data": { "file": "file:///tmp/a.png" } }
            ])
        );
    }
}
