use std::sync::Arc;

/// Maximum UTF-8 byte length of a procedure subscription event ID (`PROTOCOL.md` RESUME-02).
pub const MAX_EVENT_ID_BYTES: usize = 1024;

/// Validate a procedure subscription event ID against the shared wire grammar (`PROTOCOL.md` RESUME-02).
///
/// An event ID must be 1..=1,024 ASCII bytes using only `A-Z`, `a-z`, `0-9`, `.`, `_`, `~`, `:`, `+`,
/// `/`, `=`, and `-`. Whitespace, commas, control characters, and non-ASCII bytes are forbidden so
/// IDs survive HTTP header transport, SSE framing, and Fetch normalization without mutation.
pub fn is_valid_event_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_EVENT_ID_BYTES
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'~' | b':' | b'+' | b'/' | b'=' | b'-')
        })
}

/// Validate a transport-supplied `Last-Event-ID` value (`PROTOCOL.md` RESUME-03).
///
/// Returns `Ok(None)` when absent, `Ok(Some(id))` for a valid event ID on a resumable
/// subscription, or `Err(static_message)` for invalid, oversized, or misplaced IDs.
/// Error messages never echo the raw value.
pub fn validate_last_event_id(
    id: Option<&str>,
    resumable: bool,
) -> Result<Option<Arc<str>>, &'static str> {
    match id {
        None => Ok(None),
        Some(_) if !resumable => Err("Last-Event-ID is only supported on resumable subscriptions"),
        Some(raw) if is_valid_event_id(raw) => Ok(Some(Arc::from(raw))),
        Some(_) => Err("invalid Last-Event-ID"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_id_grammar_bounds_and_alphabet() {
        let max = "a".repeat(MAX_EVENT_ID_BYTES);
        for id in ["0", "epoch:42", "aB9._~:+/=-", max.as_str()] {
            assert!(is_valid_event_id(id), "{id:?}");
        }
        let too_long = "a".repeat(MAX_EVENT_ID_BYTES + 1);
        for id in [
            "",
            too_long.as_str(),
            " ",
            " 1",
            "1 ",
            "a b",
            "a\tb",
            "a\nb",
            "a\rb",
            "a\0b",
            "a,b",
            "a;b",
            "é",
            "🚀",
        ] {
            assert!(!is_valid_event_id(id), "{id:?}");
        }
    }

    #[test]
    fn validate_last_event_id_enforces_resumable_and_grammar() {
        assert_eq!(validate_last_event_id(None, false), Ok(None));
        assert_eq!(validate_last_event_id(None, true), Ok(None));
        assert_eq!(
            validate_last_event_id(Some("epoch:7"), true),
            Ok(Some(Arc::from("epoch:7")))
        );
        assert!(validate_last_event_id(Some("epoch:7"), false).is_err());
        for bad in ["", "a,b", "bad id"] {
            assert!(validate_last_event_id(Some(bad), true).is_err(), "{bad:?}");
        }
    }
}
