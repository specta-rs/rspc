use std::sync::Arc;

use crate::context_header::{HeaderLookup, HeaderLookupResult};

/// Maximum UTF-8 byte length of a procedure subscription event ID (`PROTOCOL.md` RESUME-02).
pub const MAX_EVENT_ID_BYTES: usize = 1024;

/// Validate a procedure subscription event ID against the shared wire grammar (`PROTOCOL.md` RESUME-02).
///
/// An event ID must be 1–1,024 ASCII bytes using only `A-Z`, `a-z`, `0-9`, `.`, `_`, `~`, `:`, `+`,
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

/// Extract and strictly validate the incoming `Last-Event-ID` request header (`PROTOCOL.md` RESUME-03).
///
/// Returns `Ok(None)` when absent, `Ok(Some(id))` for a single valid event ID on a resumable
/// subscription, or `Err(static_message)` for duplicate, invalid, oversized, or misplaced headers.
/// Error messages never echo the raw header value.
pub fn parse_last_event_id(
    headers: &dyn HeaderLookup,
    resumable: bool,
) -> Result<Option<Arc<str>>, &'static str> {
    match headers.lookup_header("last-event-id") {
        HeaderLookupResult::Missing => Ok(None),
        HeaderLookupResult::Duplicate => Err("duplicate Last-Event-ID header"),
        HeaderLookupResult::Single(_) if !resumable => {
            Err("Last-Event-ID is only supported on resumable subscriptions")
        }
        HeaderLookupResult::Single(raw) if is_valid_event_id(raw) => Ok(Some(Arc::from(raw))),
        HeaderLookupResult::Single(_) | HeaderLookupResult::InvalidBytes => {
            Err("invalid Last-Event-ID header")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers every lookup of the resume header with one fixed outcome.
    impl HeaderLookup for HeaderLookupResult<'static> {
        fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_> {
            assert_eq!(name, "last-event-id");
            *self
        }
    }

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
    fn parse_last_event_id_enforces_resumable_and_single_valid_header() {
        use HeaderLookupResult::{Duplicate, InvalidBytes, Missing, Single};

        assert_eq!(parse_last_event_id(&Missing, false), Ok(None));
        assert_eq!(parse_last_event_id(&Missing, true), Ok(None));
        assert_eq!(
            parse_last_event_id(&Single("epoch:7"), true),
            Ok(Some(Arc::from("epoch:7")))
        );
        assert!(parse_last_event_id(&Single("epoch:7"), false).is_err());
        for bad in [Single(""), Single("a,b"), Duplicate, InvalidBytes] {
            assert!(parse_last_event_id(&bad, true).is_err(), "{bad:?}");
        }
    }
}
