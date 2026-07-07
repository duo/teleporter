use serde_json::Value;

/// The five wire shapes an OneBot heartbeat's `status.online` can take, kept distinct because they
/// mean different things for account-liveness diagnostics.
///
/// Per the OneBot `get_status` contract a heartbeat's `status` mirrors `get_status`, where
/// `online: null` explicitly means "the online state could not be queried" — it is NOT the account
/// being offline. Collapsing `null`/absent into `false` would turn a `true -> null -> false`
/// sequence into a silent re-baseline at `false` and lose the real offline transition, so the
/// recogniser preserves the distinction and lets the caller keep its last *known* boolean across
/// `Unqueryable`/`Absent`/`Invalid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineWire {
    /// `status.online` was a JSON boolean — a real, known account online state.
    Known(bool),
    /// `status.online` was JSON `null` — the peer could not query the state (not offline).
    Unqueryable,
    /// `status` was missing, or a `status` object had no `online` key — non-conforming for a
    /// standard QQ heartbeat, but nothing about the account was actually observed.
    Absent,
    /// A schema violation: `status` was present but not an object, or `status.online` was present
    /// but neither boolean nor null (string, number, object, array).
    Invalid,
}

/// A KNOWN account online observation extracted from a heartbeat: the boolean state plus the wire
/// `time` it was reported at. Carried up the ingress layers ([`OnlineWire::Known`] →
/// `NormalizedOneBotInput::AccountOnline` → `OneBotPipelineInput` → `OneBotIngressOutcome`) so the
/// operator notification can be timestamped.
///
/// `observed_at` is diagnostic-only — it timestamps the human-facing WARN/push and is NEVER used for
/// ordering or the transition decision (ordering derives from the registration epoch + per-session
/// sequence, not wall time, which a misconfigured client could backdate). It is `None` when the
/// heartbeat omitted or malformed its `time` field, and the notification then simply omits the stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountOnlineObservation {
    /// The KNOWN account online state from `status.online` (a real boolean, never a coerced default).
    pub online: bool,
    /// The heartbeat's wire `time` (Unix seconds) if present and integral; `None` otherwise.
    pub observed_at: Option<i64>,
}

/// Recognise an OneBot heartbeat meta event and classify its `status.online`.
///
/// Returns `None` for any non-heartbeat value; `Some(OnlineWire)` for a heartbeat. The guard matches
/// the already-parsed `meta_event_type` field rather than searching the raw frame text, so an
/// escaped spelling (`"heartbeat"`) is still recognised and an ordinary message whose *text*
/// merely contains the word `heartbeat` is not misclassified. `raw` is the retained event JSON of an
/// `OneBotEvent::Meta` (matching that variant already proves `post_type == "meta_event"`), so no
/// second parse of the frame is performed.
pub fn recognize_heartbeat_online(raw: &Value) -> Option<OnlineWire> {
    // Guard on the PARSED `post_type` + `meta_event_type` (not a raw-text search), so an escaped
    // spelling (`"heartbeat"`) is still recognised and an ordinary message whose text merely
    // contains "heartbeat" is not. `post_type` is checked too so the recogniser is correct in
    // isolation even though its sole caller only passes `OneBotEvent::Meta` raw (which already
    // implies `post_type == "meta_event"`).
    if raw.get("post_type").and_then(Value::as_str) != Some("meta_event")
        || raw.get("meta_event_type").and_then(Value::as_str) != Some("heartbeat")
    {
        return None;
    }

    // The OneBot `get_status` contract requires `status` to be an object. Classify precisely:
    //   - `status` key entirely missing          -> Absent   (non-conforming, but nothing observed)
    //   - `status` present but NOT an object      -> Invalid  (schema violation)
    //   - `status` object without an `online` key -> Absent
    //   - `status.online` bool / null / other     -> Known / Unqueryable / Invalid
    let Some(status) = raw.get("status") else {
        return Some(OnlineWire::Absent);
    };
    let Some(status) = status.as_object() else {
        return Some(OnlineWire::Invalid);
    };
    Some(match status.get("online") {
        None => OnlineWire::Absent,
        Some(Value::Bool(online)) => OnlineWire::Known(*online),
        Some(Value::Null) => OnlineWire::Unqueryable,
        Some(_) => OnlineWire::Invalid,
    })
}

/// Read a heartbeat's wire `time` (a Unix-seconds timestamp) as an `i64`, or `None` when the field
/// is missing or not a JSON integer. Meant to be called on a value already recognised as a heartbeat
/// (see [`recognize_heartbeat_online`]) purely to stamp the observation for the operator
/// notification. A string / float / `null` / absent `time` yields `None` — the notification then
/// omits the timestamp rather than reporting a coerced or fabricated value. (`serde_json`'s
/// [`Value::as_i64`] already returns `None` for a non-integral or out-of-range number.)
pub fn heartbeat_observed_at(raw: &Value) -> Option<i64> {
    raw.get("time").and_then(Value::as_i64)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{OnlineWire, heartbeat_observed_at, recognize_heartbeat_online};

    fn heartbeat_with_status(status: Value) -> Value {
        json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "time": 1710000000,
            "self_id": 10001,
            "status": status,
            "interval": 15000
        })
    }

    #[test]
    fn known_true_when_online_is_true() {
        let event = heartbeat_with_status(json!({ "online": true, "good": true }));
        assert_eq!(
            recognize_heartbeat_online(&event),
            Some(OnlineWire::Known(true))
        );
    }

    #[test]
    fn known_false_when_online_is_false() {
        // `false` must never be treated as a falsy "absent" — it is a real offline transition.
        let event = heartbeat_with_status(json!({ "online": false, "good": false }));
        assert_eq!(
            recognize_heartbeat_online(&event),
            Some(OnlineWire::Known(false))
        );
    }

    #[test]
    fn unqueryable_when_online_is_null() {
        // OneBot get_status: `online: null` = "could not be queried", NOT offline.
        let event = heartbeat_with_status(json!({ "online": null }));
        assert_eq!(
            recognize_heartbeat_online(&event),
            Some(OnlineWire::Unqueryable)
        );
    }

    #[test]
    fn absent_when_online_key_missing() {
        let event = heartbeat_with_status(json!({ "good": true }));
        assert_eq!(recognize_heartbeat_online(&event), Some(OnlineWire::Absent));
    }

    #[test]
    fn absent_when_status_object_missing() {
        let event = json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "time": 1710000000,
            "self_id": 10001,
            "interval": 15000
        });
        assert_eq!(recognize_heartbeat_online(&event), Some(OnlineWire::Absent));
    }

    #[test]
    fn invalid_when_status_is_present_but_not_an_object() {
        // The get_status contract requires `status` to be an OBJECT. A present-but-non-object
        // `status` is a schema violation (Invalid), distinct from a MISSING `status` (Absent).
        for non_object in [
            json!(null),
            json!("ok"),
            json!(1),
            json!(true),
            json!([{ "online": true }]),
        ] {
            let event = heartbeat_with_status(non_object.clone());
            assert_eq!(
                recognize_heartbeat_online(&event),
                Some(OnlineWire::Invalid),
                "status={non_object:?} is a present non-object -> Invalid, not Absent"
            );
        }
    }

    #[test]
    fn absent_when_online_is_on_a_wrong_nested_path() {
        // `online` nested under some other key is NOT `status.online`; the top-level key is missing.
        let event = heartbeat_with_status(json!({ "sub": { "online": true } }));
        assert_eq!(recognize_heartbeat_online(&event), Some(OnlineWire::Absent));
    }

    #[test]
    fn invalid_when_online_is_non_boolean() {
        for weird in [
            json!("true"),
            json!(1),
            json!({ "nested": true }),
            json!([true]),
        ] {
            let event = heartbeat_with_status(json!({ "online": weird }));
            assert_eq!(
                recognize_heartbeat_online(&event),
                Some(OnlineWire::Invalid),
                "online={weird:?} must classify as Invalid, not a known state"
            );
        }
    }

    #[test]
    fn none_for_non_heartbeat_meta_event() {
        let lifecycle = json!({
            "post_type": "meta_event",
            "meta_event_type": "lifecycle",
            "sub_type": "connect",
            "self_id": 10001,
            "status": { "online": true }
        });
        assert_eq!(recognize_heartbeat_online(&lifecycle), None);
    }

    #[test]
    fn none_when_meta_event_type_missing() {
        let event = json!({
            "post_type": "meta_event",
            "self_id": 10001,
            "status": { "online": true }
        });
        assert_eq!(recognize_heartbeat_online(&event), None);
    }

    #[test]
    fn none_when_meta_event_type_is_not_a_string() {
        let event = json!({
            "post_type": "meta_event",
            "meta_event_type": 123,
            "self_id": 10001,
            "status": { "online": false }
        });
        assert_eq!(recognize_heartbeat_online(&event), None);
    }

    #[test]
    fn none_when_post_type_is_not_meta_event() {
        // Even with meta_event_type=="heartbeat", a wrong post_type must not be recognised — the
        // recogniser stays correct in isolation regardless of caller.
        let event = json!({
            "post_type": "message",
            "meta_event_type": "heartbeat",
            "self_id": 10001,
            "status": { "online": false }
        });
        assert_eq!(recognize_heartbeat_online(&event), None);
    }

    #[test]
    fn recognises_escaped_heartbeat_spelling() {
        // The value is spelled with a JSON \u escape; serde decodes it to "heartbeat" before we
        // compare. The RAW string deliberately lacks the literal token, so a substring search would
        // MISS this — proving the recogniser must (and does) operate on the parsed value.
        // `\u0061` decodes to 'a', so serde reads the value as "heartbeat" while the RAW text
        // does not contain the literal token.
        let raw = r#"{
            "post_type": "meta_event",
            "meta_event_type": "heartbe\u0061t",
            "self_id": 10001,
            "status": { "online": false }
        }"#;
        assert!(
            !raw.contains("heartbeat"),
            "fixture must NOT contain the literal token, else it does not test the escaped path"
        );
        let event: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(event["meta_event_type"], json!("heartbeat"));
        assert_eq!(
            recognize_heartbeat_online(&event),
            Some(OnlineWire::Known(false))
        );
    }

    #[test]
    fn does_not_misclassify_message_containing_the_word_heartbeat() {
        // An ordinary group message whose text mentions "heartbeat" and even carries a status-shaped
        // field must NOT be treated as a heartbeat: its post_type is "message".
        let message = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10001,
            "message": [{ "type": "text", "data": { "text": "my heartbeat online is true" } }],
            "status": { "online": false }
        });
        assert_eq!(recognize_heartbeat_online(&message), None);
    }

    #[test]
    fn observed_at_reads_an_integer_time() {
        let event = heartbeat_with_status(json!({ "online": true }));
        // The fixture stamps `time: 1710000000`.
        assert_eq!(heartbeat_observed_at(&event), Some(1710000000));
    }

    #[test]
    fn observed_at_accepts_zero_and_negative_integers() {
        // `observed_at` is display-only; it does not reject an implausible timestamp (a client with a
        // wrong clock), it only distinguishes "an integer was present" from "no usable time".
        for time in [json!(0), json!(-5), json!(i64::MAX), json!(i64::MIN)] {
            let event = json!({
                "post_type": "meta_event",
                "meta_event_type": "heartbeat",
                "time": time.clone(),
                "self_id": 10001,
                "status": { "online": true }
            });
            assert_eq!(
                heartbeat_observed_at(&event),
                time.as_i64(),
                "time={time:?} should read back as its i64"
            );
        }
    }

    #[test]
    fn observed_at_is_none_when_time_is_missing_or_not_an_integer() {
        // Missing, null, string, and float (even integral-valued) all yield None rather than a
        // coerced value — the notification then omits the stamp instead of fabricating one.
        for time in [
            None,
            Some(json!(null)),
            Some(json!("1710000000")),
            Some(json!(1710000000.5)),
            Some(json!(1.0)),
        ] {
            let mut event = json!({
                "post_type": "meta_event",
                "meta_event_type": "heartbeat",
                "self_id": 10001,
                "status": { "online": true }
            });
            if let Some(time) = &time {
                event["time"] = time.clone();
            }
            assert_eq!(
                heartbeat_observed_at(&event),
                None,
                "time={time:?} must not read back as an i64"
            );
        }
    }

    #[test]
    fn does_not_misclassify_message_with_base64_containing_heartbeat() {
        // A base64 media payload can coincidentally contain the token "heartbeat"; a substring
        // prefilter would false-positive and force a parse, but the parsed-field guard does not.
        // "heartbeat" is all lowercase letters, every one a valid base64 character, so a base64 blob
        // can literally contain the token. A naive substring prefilter would false-positive here.
        let message = json!({
            "post_type": "message",
            "message_type": "private",
            "self_id": 10001,
            "message": [{ "type": "image", "data": { "file": "base64://c2FtcGxlheartbeatcGF5bG9hZA" } }]
        });
        assert!(
            message.to_string().contains("heartbeat"),
            "fixture must actually contain the token to exercise the false-positive branch"
        );
        assert_eq!(recognize_heartbeat_online(&message), None);
    }
}
