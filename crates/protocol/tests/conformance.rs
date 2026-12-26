#![allow(clippy::unwrap_used)]
use rspc_procedure::{
    DynOutput, ProcedureError, ProcedureKind, ResolverError, StreamFreshness, freshness::Deps,
};
use rspc_protocol::{Encoder, Frame, Outcome};

fn item() -> Result<DynOutput<'static>, ProcedureError> {
    Err(ProcedureError::Middleware(
        ResolverError::from_value("denied").with_status(403),
    ))
}

#[test]
fn unary_requires_one_item_and_preserves_change_after_execution() {
    for count in 0..=2 {
        let deps = Deps::new();
        rspc_procedure::freshness::__private::push_static_write(&deps, "Todos".into());
        let sf = StreamFreshness {
            deps,
            runtime: None,
            max_age: None,
        };
        let mut encoder =
            Encoder::unary_with_freshness(None, ProcedureKind::Mutation, Some(sf), None);
        let mut value = 1;
        if count > 0 {
            assert!(
                encoder
                    .on_next(Some(Ok(DynOutput::new_serialize(&mut value))))
                    .is_none()
            );
        }
        let frame = encoder
            .on_next((count == 2).then(|| Ok(DynOutput::new_serialize(&mut value))))
            .unwrap();
        assert_eq!(
            frame.outcome,
            if count == 1 {
                Outcome::Ok
            } else {
                Outcome::Internal
            }
        );
        // Zero items (uncommitted) emits no change; once item 1 ran, change metadata is preserved
        // even if a broken stream yields a second item so clients still reconcile.
        assert_eq!(frame.change.is_some(), count >= 1);
        assert_eq!(frame.json.contains(r#""change""#), count >= 1);
        assert!(encoder.on_next(None).is_none());
    }

    // With a changelog runtime, a multi-item unary mutation still preserves pending_change.
    let log = std::sync::Arc::new(rspc_procedure::freshness::InMemoryChangeLog::new());
    let runtime = rspc_procedure::freshness::FreshnessRuntime {
        changelog: Some(rspc_procedure::freshness::SharedChangeLog::new(log)),
        max_tags: rspc_procedure::freshness::DEFAULT_MAX_TAGS,
    };
    let deps = Deps::with_context(runtime.max_tags, runtime.changelog.clone());
    rspc_procedure::freshness::__private::bind_scope(
        &deps,
        rspc_procedure::freshness::FreshnessScope::shared(),
    );
    rspc_procedure::freshness::__private::push_static_write(&deps, "Todos".into());
    let mut encoder = Encoder::unary_with_freshness(
        None,
        ProcedureKind::Mutation,
        Some(StreamFreshness {
            deps,
            runtime: Some(runtime),
            max_age: None,
        }),
        None,
    );
    let mut value = 1;
    assert!(
        encoder
            .on_next(Some(Ok(DynOutput::new_serialize(&mut value))))
            .is_none()
    );
    let frame = encoder
        .on_next(Some(Ok(DynOutput::new_serialize(&mut value))))
        .unwrap();
    assert_eq!(frame.outcome, Outcome::Internal);
    assert!(frame.pending_change.is_some());
}

#[test]
fn committed_receipt_bounds_escaped_tags_even_on_an_internal_frame() {
    use rspc_procedure::freshness::{ChangeEvent, DEFAULT_CHANGE_BYTE_BUDGET};
    let mut frame = Frame::internal("private");
    frame.attach_change(
        ChangeEvent {
            tags: vec!["Items/1".into()],
            evict: vec![format!("Secret/{}", "\0".repeat(1_000))],
            ..ChangeEvent::default()
        },
        Some(1),
    );
    assert_eq!(frame.outcome, Outcome::Internal);
    let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
    assert_eq!(
        json["change"],
        serde_json::json!({"tags":["Items/1"],"evict":["Secret"]})
    );
    let change = frame.change.unwrap();
    assert!(
        serde_json::to_vec(&(change.tags, change.evict))
            .unwrap()
            .len()
            <= DEFAULT_CHANGE_BYTE_BUDGET
    );
}

#[test]
fn stream_emits_one_terminal_frame_including_shutdown() {
    for outcome in [
        Outcome::Done,
        Outcome::Middleware(403),
        Outcome::Unavailable,
    ] {
        let mut encoder = Encoder::subscription(None);
        assert_eq!(
            encoder
                .on_next(Some(Ok(DynOutput::new_serialize(&mut 1))))
                .unwrap()
                .outcome,
            Outcome::Ok
        );
        let frame = match outcome {
            Outcome::Done => encoder.on_next(None),
            Outcome::Unavailable => encoder.shutdown(),
            _ => encoder.on_next(Some(item())),
        }
        .unwrap();
        assert_eq!(frame.outcome, outcome);
        assert!(encoder.is_finished());
        assert!(encoder.on_next(Some(item())).is_none());
        assert!(encoder.on_next(None).is_none());
        assert!(encoder.shutdown().is_none());
    }
}

#[test]
fn internal_and_oversized_errors_keep_private_data_off_the_wire() {
    for (status, limit) in [(500, None), (403, Some(8))] {
        let frame = Frame::error(
            ProcedureError::Middleware(ResolverError::from_value("private").with_status(status)),
            limit,
        );
        assert_eq!(frame.outcome, Outcome::Internal);
        assert!(!frame.json.contains("private"));
        assert!(frame.log_error.is_some());
    }
}

#[test]
fn private_status_suppresses_payload_and_retains_source_in_every_encoder() {
    for make in [ProcedureError::Resolver, ProcedureError::Middleware] {
        let error = || {
            make(
                ResolverError::new(
                    "hidden payload",
                    Some(std::io::Error::other("hidden cause")),
                )
                .with_status(503),
            )
        };
        assert!(!serde_json::to_string(&error()).unwrap().contains("hidden"));
        for mut encoder in [Encoder::unary(None), Encoder::subscription(None)] {
            let frame = encoder.on_next(Some(Err(error()))).unwrap();
            assert_eq!(frame.outcome, Outcome::Internal);
            assert_eq!(frame.json, Frame::internal("").json);
            assert!(frame.log_error.unwrap().contains("hidden cause"));
            assert!(encoder.on_next(None).is_none());
        }
    }
}

fn resumable(limit: Option<usize>) -> Encoder {
    Encoder::subscription(limit).resumable(true)
}

/// Feed one `ok` item carrying `event_id` and return its frame.
fn emit(encoder: &mut Encoder, event_id: Option<&str>) -> Frame {
    let mut value = 1u32;
    let item = DynOutput::new_serialize(&mut value).with_event_id(event_id);
    encoder.on_next(Some(Ok(item))).unwrap()
}

#[test]
fn resumable_subscription_tracks_valid_ids_and_omits_untracked_or_terminal_ids() {
    let mut encoder = resumable(None);
    // An untracked item never inherits an earlier ID; duplicate or replayed IDs pass through.
    for id in [Some("seq-1"), None, Some("seq-1")] {
        let frame = emit(&mut encoder, id);
        assert_eq!(
            (frame.outcome, frame.event_id.as_deref()),
            (Outcome::Ok, id)
        );
    }

    // Terminal done, shutdown and error frames never carry an event ID.
    let done = encoder.on_next(None).unwrap();
    assert_eq!((done.outcome, done.event_id), (Outcome::Done, None));
    assert!(encoder.is_finished());
    assert_eq!(resumable(None).shutdown().unwrap().event_id, None);
    assert_eq!(
        resumable(None).on_next(Some(item())).unwrap().event_id,
        None
    );
}

#[test]
fn resumable_encoder_rejects_invalid_or_disallowed_event_ids_with_fixed_internal() {
    let too_long = "a".repeat(rspc_procedure::MAX_EVENT_ID_BYTES + 1);
    for bad_id in [
        "",
        "has space",
        "has\ttab",
        "has\rcr",
        "has\nlf",
        "has\0nul",
        "has,comma",
        "semi;colon",
        "utf8-é",
        too_long.as_str(),
    ] {
        let mut encoder = resumable(None);
        let frame = emit(&mut encoder, Some(bad_id));
        assert_eq!(frame.outcome, Outcome::Internal, "bad id {bad_id:?}");
        assert_eq!(frame.event_id, None);
        assert_eq!(frame.json, Frame::internal("").json);
        assert!(frame.log_error.is_some());
        assert!(encoder.is_finished());
        // No subsequent done or item after terminal Internal.
        assert!(encoder.on_next(None).is_none());
    }

    // A non-resumable subscription or a unary call emitting a valid event ID fails the same way.
    for mut encoder in [Encoder::subscription(None), Encoder::unary(None)] {
        let frame = emit(&mut encoder, Some("ok-1"));
        assert_eq!((frame.outcome, frame.event_id), (Outcome::Internal, None));
        assert!(encoder.is_finished());
    }
}

#[test]
fn resumable_event_id_is_independent_of_lim_02_envelope_limit() {
    let max_id = "k".repeat(rspc_procedure::MAX_EVENT_ID_BYTES);
    let exact_json = r#"{"type":"ok","data":1}"#;
    let frame = emit(&mut resumable(Some(exact_json.len())), Some(&max_id));
    assert_eq!(frame.outcome, Outcome::Ok);
    assert_eq!(frame.json, exact_json);
    assert_eq!(frame.event_id.as_deref(), Some(max_id.as_str()));

    // One byte over LIM-02 fails with Internal and strips the event ID.
    let mut over = resumable(Some(exact_json.len() - 1));
    let frame = emit(&mut over, Some("seq-1"));
    assert_eq!((frame.outcome, frame.event_id), (Outcome::Internal, None));
    assert!(over.is_finished());
}
