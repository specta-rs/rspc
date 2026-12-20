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
            scope: None,
            rev: None,
            unversioned: false,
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
