use serde::Deserialize;

pub fn deserialize_string_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Number(number) => Ok(number.to_string()),
        serde_json::Value::String(value) => Ok(value),
        other => Err(serde::de::Error::custom(format!(
            "expected string or number id, found {other}"
        ))),
    }
}

/// Deserialize a value while treating an explicit JSON `null` as `T::default()`. Boundary events
/// from external OneBot peers spell "absent" both ways — a missing key AND `"field": null` (Go
/// implementations marshal nil values as null) — but `#[serde(default)]` covers only the missing
/// key. Pair this with `#[serde(default)]` on required-shaped fields like `nickname: String` so a
/// null never fails the whole event.
pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn deserialize_optional_string_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<serde_json::Value>::deserialize(deserializer)? {
        Some(serde_json::Value::Number(number)) => Ok(Some(number.to_string())),
        Some(serde_json::Value::String(value)) => Ok(Some(value)),
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected string, number, or null id, found {other}"
        ))),
    }
}

/// Best-effort variant of [`deserialize_optional_string_id`] that NEVER errors: a string or an
/// integer number becomes `Some` (stringified); null, a missing key, and ANY other shape
/// (float/bool/array/object) become `None`. Response payloads like `FileInfo` are decoded
/// all-or-nothing — they have no per-segment degradation fallback the way message segments do
/// (their `decode!` catches a field-level `Err` and downgrades just that segment) — so a
/// field-level `Err` here would fail the WHOLE response, which is exactly the failure this helper
/// exists to prevent. Reserve it for fields nothing downstream consumes.
pub fn deserialize_optional_string_id_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<serde_json::Value>::deserialize(deserializer)? {
        Some(serde_json::Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Ok(Some(number.to_string()))
        }
        Some(serde_json::Value::String(value)) => Ok(Some(value)),
        _ => Ok(None),
    }
}

/// Deserialize an `f64` coordinate from a JSON number OR a numeric string. The OneBot v11 spec's
/// own `location` example spells lat/lon as strings (`"lat": "39.8969426"`), and Go-based peers
/// marshal segment data values as strings; NapCat-style peers send numbers. Non-finite strings are
/// rejected — "NaN"/"inf" DO parse via `str::parse::<f64>`, and a NaN coordinate would otherwise
/// flow into the Telegram geo-point send path. Returning `Err` is safe here, unlike in
/// [`deserialize_optional_string_id_lenient`]'s response-payload context: `LocationSegment` is
/// decoded through the segment `decode!` fallback, so a field-level `Err` degrades only that one
/// segment to Unknown without dropping the surrounding event.
pub fn deserialize_f64_number_or_string<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Number(number) => number
            .as_f64()
            .ok_or_else(|| serde::de::Error::custom(format!("unrepresentable number {number}"))),
        serde_json::Value::String(text) => match text.trim().parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(value),
            _ => Err(serde::de::Error::custom(format!(
                "expected numeric string, found {text:?}"
            ))),
        },
        other => Err(serde::de::Error::custom(format!(
            "expected number or numeric string, found {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    /// Helper struct that exercises `deserialize_string_id` via serde.
    #[derive(Debug, Deserialize, PartialEq)]
    struct StringIdHolder {
        #[serde(deserialize_with = "super::deserialize_string_id")]
        id: String,
    }

    /// Helper struct that exercises `deserialize_optional_string_id` via serde.
    #[derive(Debug, Deserialize, PartialEq)]
    struct OptionalStringIdHolder {
        #[serde(default, deserialize_with = "super::deserialize_optional_string_id")]
        id: Option<String>,
    }

    /// Helper struct that exercises `deserialize_optional_string_id_lenient` via serde.
    #[derive(Debug, Deserialize, PartialEq)]
    struct LenientOptionalStringIdHolder {
        #[serde(
            default,
            deserialize_with = "super::deserialize_optional_string_id_lenient"
        )]
        id: Option<String>,
    }

    /// Helper struct that exercises `deserialize_f64_number_or_string` via serde.
    #[derive(Debug, Deserialize, PartialEq)]
    struct LenientF64Holder {
        #[serde(deserialize_with = "super::deserialize_f64_number_or_string")]
        value: f64,
    }

    // ── deserialize_string_id ──────────────────────────────────────────

    #[test]
    fn string_id_from_integer() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": 12345}"#).unwrap();
        assert_eq!(holder.id, "12345");
    }

    #[test]
    fn string_id_from_negative_integer() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": -100}"#).unwrap();
        assert_eq!(holder.id, "-100");
    }

    #[test]
    fn string_id_from_float() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": 3.14}"#).unwrap();
        assert_eq!(holder.id, "3.14");
    }

    #[test]
    fn string_id_from_zero() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": 0}"#).unwrap();
        assert_eq!(holder.id, "0");
    }

    #[test]
    fn string_id_from_large_number() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": 9999999999999}"#).unwrap();
        assert_eq!(holder.id, "9999999999999");
    }

    #[test]
    fn string_id_from_string() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": "abc123"}"#).unwrap();
        assert_eq!(holder.id, "abc123");
    }

    #[test]
    fn string_id_from_empty_string() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": ""}"#).unwrap();
        assert_eq!(holder.id, "");
    }

    #[test]
    fn string_id_from_numeric_string() {
        let holder: StringIdHolder = serde_json::from_str(r#"{"id": "42"}"#).unwrap();
        assert_eq!(holder.id, "42");
    }

    #[test]
    fn string_id_rejects_null() {
        let result = serde_json::from_str::<StringIdHolder>(r#"{"id": null}"#);
        assert!(result.is_err());
    }

    #[test]
    fn string_id_rejects_bool() {
        let result = serde_json::from_str::<StringIdHolder>(r#"{"id": true}"#);
        assert!(result.is_err());
    }

    #[test]
    fn string_id_rejects_array() {
        let result = serde_json::from_str::<StringIdHolder>(r#"{"id": [1, 2]}"#);
        assert!(result.is_err());
    }

    #[test]
    fn string_id_rejects_object() {
        let result = serde_json::from_str::<StringIdHolder>(r#"{"id": {"a": 1}}"#);
        assert!(result.is_err());
    }

    // ── deserialize_optional_string_id ─────────────────────────────────

    #[test]
    fn optional_string_id_some_integer() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{"id": 999}"#).unwrap();
        assert_eq!(holder.id, Some("999".to_owned()));
    }

    #[test]
    fn optional_string_id_some_negative_integer() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{"id": -1}"#).unwrap();
        assert_eq!(holder.id, Some("-1".to_owned()));
    }

    #[test]
    fn optional_string_id_some_string() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{"id": "hello"}"#).unwrap();
        assert_eq!(holder.id, Some("hello".to_owned()));
    }

    #[test]
    fn optional_string_id_some_empty_string() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{"id": ""}"#).unwrap();
        assert_eq!(holder.id, Some(String::new()));
    }

    #[test]
    fn optional_string_id_explicit_null() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{"id": null}"#).unwrap();
        assert_eq!(holder.id, None);
    }

    #[test]
    fn optional_string_id_missing_field() {
        let holder: OptionalStringIdHolder = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(holder.id, None);
    }

    #[test]
    fn optional_string_id_rejects_bool() {
        let result = serde_json::from_str::<OptionalStringIdHolder>(r#"{"id": false}"#);
        assert!(result.is_err());
    }

    #[test]
    fn optional_string_id_rejects_array() {
        let result = serde_json::from_str::<OptionalStringIdHolder>(r#"{"id": []}"#);
        assert!(result.is_err());
    }

    #[test]
    fn optional_string_id_rejects_object() {
        let result = serde_json::from_str::<OptionalStringIdHolder>(r#"{"id": {}}"#);
        assert!(result.is_err());
    }

    // ── deserialize_optional_string_id_lenient ─────────────────────────

    #[test]
    fn lenient_optional_string_id_some_integer() {
        let holder: LenientOptionalStringIdHolder =
            serde_json::from_str(r#"{"id": 1024}"#).unwrap();
        assert_eq!(holder.id, Some("1024".to_owned()));
    }

    #[test]
    fn lenient_optional_string_id_some_negative_integer() {
        let holder: LenientOptionalStringIdHolder = serde_json::from_str(r#"{"id": -1}"#).unwrap();
        assert_eq!(holder.id, Some("-1".to_owned()));
    }

    #[test]
    fn lenient_optional_string_id_some_string() {
        let holder: LenientOptionalStringIdHolder =
            serde_json::from_str(r#"{"id": "2048"}"#).unwrap();
        assert_eq!(holder.id, Some("2048".to_owned()));
    }

    #[test]
    fn lenient_optional_string_id_null_and_missing() {
        let null: LenientOptionalStringIdHolder = serde_json::from_str(r#"{"id": null}"#).unwrap();
        assert_eq!(null.id, None);
        let missing: LenientOptionalStringIdHolder = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(missing.id, None);
    }

    #[test]
    fn lenient_optional_string_id_other_shapes_become_none() {
        // Never an Err: an Err on this field would fail the whole enclosing response decode.
        for raw in [
            r#"{"id": 3.14}"#,
            r#"{"id": true}"#,
            r#"{"id": [1]}"#,
            r#"{"id": {}}"#,
        ] {
            let holder: LenientOptionalStringIdHolder = serde_json::from_str(raw).unwrap();
            assert_eq!(holder.id, None, "input {raw} must degrade to None");
        }
    }

    // ── deserialize_f64_number_or_string ───────────────────────────────

    #[test]
    fn lenient_f64_from_numbers() {
        let integer: LenientF64Holder = serde_json::from_str(r#"{"value": 42}"#).unwrap();
        assert_eq!(integer.value, 42.0);
        let float: LenientF64Holder = serde_json::from_str(r#"{"value": 31.23037}"#).unwrap();
        assert_eq!(float.value, 31.23037);
        let negative: LenientF64Holder = serde_json::from_str(r#"{"value": -116.31}"#).unwrap();
        assert_eq!(negative.value, -116.31);
    }

    #[test]
    fn lenient_f64_from_numeric_strings() {
        let spec_style: LenientF64Holder =
            serde_json::from_str(r#"{"value": "39.8969426"}"#).unwrap();
        assert_eq!(spec_style.value, 39.8969426);
        let negative: LenientF64Holder = serde_json::from_str(r#"{"value": "-116.31"}"#).unwrap();
        assert_eq!(negative.value, -116.31);
        let padded: LenientF64Holder = serde_json::from_str(r#"{"value": " 39.9 "}"#).unwrap();
        assert_eq!(padded.value, 39.9);
    }

    #[test]
    fn lenient_f64_rejects_non_numeric_strings() {
        // "NaN"/"inf" DO parse via str::parse::<f64> — they must be rejected explicitly so a
        // non-finite coordinate never reaches the Telegram geo-point send path.
        for raw in [
            r#"{"value": "abc"}"#,
            r#"{"value": ""}"#,
            r#"{"value": "NaN"}"#,
            r#"{"value": "inf"}"#,
        ] {
            assert!(
                serde_json::from_str::<LenientF64Holder>(raw).is_err(),
                "input {raw} must be rejected"
            );
        }
    }

    #[test]
    fn lenient_f64_rejects_other_shapes() {
        for raw in [
            r#"{"value": null}"#,
            r#"{"value": true}"#,
            r#"{"value": [1.0]}"#,
            r#"{"value": {}}"#,
        ] {
            assert!(
                serde_json::from_str::<LenientF64Holder>(raw).is_err(),
                "input {raw} must be rejected"
            );
        }
    }
}
