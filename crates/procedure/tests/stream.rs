#![allow(clippy::unwrap_used, clippy::panic)]

use futures_executor::block_on;
use futures_util::{FutureExt, StreamExt, stream};
use rspc_procedure::{
    DynInput, Procedure, ProcedureError, ProcedureKind, ProcedureStream, ResolverError,
};

#[test]
fn immediate_error_stream_yields_once_then_ends() {
    block_on(async {
        let mut s = ProcedureStream::from(ProcedureError::NotFound);

        let first = s.next().await;
        assert!(matches!(first, Some(Err(ProcedureError::NotFound))));

        let second = s.next().await;
        assert!(second.is_none());
        assert_eq!(s.size_hint(), (0, Some(0)));
    });
}

#[test]
fn sync_panic_in_procedure_yields_unwind_error_without_repanicking() {
    block_on(async {
        let proc = Procedure::<()>::new(ProcedureKind::Query, |_, _| {
            panic!("boom during sync handler setup");
        });

        let mut s = proc.exec_with_deserializer((), serde_json::Value::Null);
        let first = s.next().await;
        assert!(matches!(first, Some(Err(ProcedureError::Unwind(_)))));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn async_panic_in_future_yields_unwind_error_then_ends() {
    block_on(async {
        let mut s = ProcedureStream::from_future::<i32, _>(async {
            panic!("boom inside future");
        });

        let first = s.next().await;
        assert!(matches!(first, Some(Err(ProcedureError::Unwind(_)))));
        assert_eq!(s.size_hint(), (0, Some(0)));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn panic_mid_stream_yields_items_then_unwind_then_ends() {
    block_on(async {
        let inner = stream::unfold(0u32, |state| async move {
            match state {
                0 | 1 => Some((Ok(state), state + 1)),
                _ => panic!("boom after two items"),
            }
        });
        let mut s = ProcedureStream::from_stream(inner);

        let v0 =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        let v1 =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert_eq!(v0, serde_json::json!(0));
        assert_eq!(v1, serde_json::json!(1));

        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Unwind(_)));
        assert_eq!(s.size_hint(), (0, Some(0)));
        assert!(s.next().await.is_none());
        // Polling again after completion stays fused.
        assert!(s.next().await.is_none());
    });
}

#[test]
fn setup_leaves_a_ready_first_item_untouched_and_next_can_drive_both_phases() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    for explicit_setup in [true, false] {
        let polls = Arc::new(AtomicUsize::new(0));
        let items = polls.clone();
        let mut stream = ProcedureStream::from_future_stream_value(async move {
            Ok(stream::iter([Ok(7u32)]).inspect(move |_| {
                items.fetch_add(1, Ordering::SeqCst);
            }))
        });
        if explicit_setup {
            stream.setup().now_or_never().unwrap().unwrap();
            stream.setup().now_or_never().unwrap().unwrap();
            assert!(stream.resolved());
            assert_eq!(polls.load(Ordering::SeqCst), 0);
        }
        let item = stream.next().now_or_never().unwrap().unwrap().unwrap();
        assert_eq!(item.as_value::<u32>(), Some(7));
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert!(stream.next().now_or_never().unwrap().is_none());
    }
}

#[test]
fn setup_consumes_rejections_and_contains_panics_without_repolling() {
    block_on(async {
        let mut immediate = ProcedureStream::from(ProcedureError::NotFound);
        let mut rejected = ProcedureStream::from_setup(async { Err(ProcedureError::NotFound) });
        for stream in [&mut immediate, &mut rejected] {
            assert!(matches!(
                stream.setup().await,
                Err(ProcedureError::NotFound)
            ));
            assert!(stream.next().await.is_none());
        }
        let mut panicked = ProcedureStream::from_setup(async { panic!("setup panic") });
        assert!(matches!(
            panicked.setup().await,
            Err(ProcedureError::Unwind(_))
        ));
        assert!(panicked.next().await.is_none());
    });
}

#[test]
fn from_future_stream_success_path_and_fused_repoll() {
    block_on(async {
        let mut s = ProcedureStream::from_future_stream(async {
            Ok(stream::iter(vec![Ok(10i32), Ok(20i32)]))
        });
        assert!(!s.resolved());

        let first =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert!(s.resolved());
        assert_eq!(first, serde_json::json!(10));
        assert_eq!(s.size_hint(), (1, Some(1)));

        let second =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert_eq!(second, serde_json::json!(20));
        assert!(s.next().await.is_none());
        assert_eq!(s.size_hint(), (0, Some(0)));
        // Polling again after completion stays fused.
        assert!(s.next().await.is_none());
    });
}

#[test]
fn from_future_stream_propagates_outer_future_error() {
    block_on(async {
        let mut s = ProcedureStream::from_future_stream::<
            i32,
            _,
            stream::Empty<Result<i32, ProcedureError>>,
        >(async { Err(ProcedureError::NotFound) });

        let first = s.next().await;
        assert!(matches!(first, Some(Err(ProcedureError::NotFound))));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn from_future_stream_value_propagates_outer_future_error() {
    block_on(async {
        let mut s =
            ProcedureStream::from_future_stream_value::<
                i32,
                _,
                stream::Empty<Result<i32, ProcedureError>>,
            >(async { Err(ResolverError::new("nope", None::<std::io::Error>).into()) });

        let first = s.next().await;
        assert!(matches!(first, Some(Err(ProcedureError::Resolver(_)))));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn from_value_constructors_roundtrip_via_as_value() {
    block_on(async {
        #[derive(Debug, PartialEq, Eq)]
        struct NonSerde(u32);

        let mut sf = ProcedureStream::from_future_value(async { Ok(NonSerde(7)) });
        let out = sf.next().await.unwrap().unwrap();
        assert!(out.as_serialize().is_none());

        let mut sf2 = ProcedureStream::from_future_value(async { Ok(NonSerde(7)) });
        assert_eq!(
            sf2.next().await.unwrap().unwrap().as_value::<NonSerde>(),
            Some(NonSerde(7))
        );
        assert!(sf2.next().await.is_none());

        let mut ss = ProcedureStream::from_stream_value(stream::iter(vec![
            Ok(NonSerde(1)),
            Ok(NonSerde(2)),
        ]));
        assert_eq!(
            ss.next().await.unwrap().unwrap().as_value::<NonSerde>(),
            Some(NonSerde(1))
        );
        assert_eq!(
            ss.next().await.unwrap().unwrap().as_value::<NonSerde>(),
            Some(NonSerde(2))
        );
        assert!(ss.next().await.is_none());

        let mut sfs = ProcedureStream::from_future_stream_value(async {
            Ok(stream::iter(vec![Ok(NonSerde(9))]))
        });
        assert_eq!(
            sfs.next().await.unwrap().unwrap().as_value::<NonSerde>(),
            Some(NonSerde(9))
        );
        assert!(sfs.next().await.is_none());
    });
}

#[test]
fn procedure_stream_map_handles_ok_and_errors_without_panicking() {
    block_on(async {
        let s = ProcedureStream::from_stream(stream::iter(vec![
            Ok(42i32),
            Err(ProcedureError::NotFound),
        ]));

        let items: Vec<Result<serde_json::Value, String>> = s
            .map(|item| match item {
                Ok(out) => {
                    serde_json::to_value(out.as_serialize().unwrap()).map_err(|e| e.to_string())
                }
                Err(err) => Err(err.variant().to_string()),
            })
            .collect()
            .await;

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].as_ref().unwrap(), &serde_json::json!(42));
        assert_eq!(items[1].as_ref().unwrap_err(), "NotFound");

        let err_items: Vec<String> = ProcedureStream::from(ProcedureError::NotFound)
            .map(|item| item.unwrap_err().variant().to_string())
            .collect()
            .await;
        assert_eq!(err_items, vec!["NotFound".to_string()]);
    });
}

#[test]
fn debug_impls_do_not_panic() {
    let mut val = 123i32;
    let input = DynInput::new_value(&mut val);
    assert!(format!("{input:?}").contains("DynInput"));

    let stream = ProcedureStream::from(ProcedureError::NotFound);
    assert!(format!("{stream:?}").contains("ProcedureStream"));

    block_on(async {
        let mut s = ProcedureStream::from_future(async { Ok(99i32) });
        let out = s.next().await.unwrap().unwrap();
        assert!(format!("{out:?}").contains("DynOutput"));
    });
}
