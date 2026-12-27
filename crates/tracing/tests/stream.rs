#![allow(clippy::unwrap_used)]

use rspc::{Procedure, Router, TestCaller};
use rspc_tracing::tracing_streams;
use serde::Serialize;
use specta::Type;
use std::fmt;
use tracing::info;

#[test]
fn router_tracing_enters_each_poll_without_debug_bounds() {
    use std::{
        sync::{Arc, Mutex},
        task::Poll,
    };
    use tracing_subscriber::{Registry, layer::Context, prelude::*};

    #[derive(Default, Clone)]
    struct Capture(Arc<Mutex<Vec<String>>>);
    impl tracing_subscriber::Layer<Registry> for Capture {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _: &tracing::Id,
            _: Context<'_, Registry>,
        ) {
            let mut fields = self.0.lock().unwrap();
            attrs.record(
                &mut |field: &tracing::field::Field, value: &dyn fmt::Debug| {
                    fields.push(format!("rspc.procedure {}={value:?}", field.name()));
                },
            );
        }

        fn on_record(
            &self,
            _: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _: Context<'_, Registry>,
        ) {
            let mut fields = self.0.lock().unwrap();
            values.record(
                &mut |field: &tracing::field::Field, value: &dyn fmt::Debug| {
                    fields.push(format!("rspc.procedure {}={value:?}", field.name()));
                },
            );
        }

        fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, Registry>) {
            let Some(span) = ctx.event_span(event) else {
                return;
            };
            let mut message = span.name().to_owned();
            event.record(
                &mut |field: &tracing::field::Field, value: &dyn fmt::Debug| {
                    use fmt::Write;
                    write!(message, " {}={value:?}", field.name()).unwrap();
                },
            );
            self.0.lock().unwrap().push(message);
        }
    }

    #[derive(serde::Deserialize, Serialize, Type)]
    struct Quiet(u32);

    let capture = Capture::default();
    let subscriber = Registry::default().with(capture.clone());
    tracing::subscriber::with_default(subscriber, || {
        let router = Router::<()>::new()
            .procedure(
                "echo",
                Procedure::builder::<String>().query(|_, v: Quiet| async move { Ok(v) }),
            )
            .procedure(
                "ticks",
                Procedure::builder::<String>().subscription(|_, _: ()| async {
                    let mut count = 0;
                    Ok(futures::stream::poll_fn(move |cx| {
                        info!("inside poll");
                        count += 1;
                        match count {
                            1 => {
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            2 => Poll::Ready(Some(Ok(Quiet(1)))),
                            _ => Poll::Ready(Some(Err("end".to_owned()))),
                        }
                    }))
                }),
            )
            .with(tracing_streams);
        let caller = TestCaller::new(router).unwrap();
        let reply: Quiet =
            futures_executor::block_on(caller.query_by_key::<_, _, String>((), "echo", &Quiet(4)))
                .unwrap();
        assert_eq!(reply.0, 4);
        let end = futures_executor::block_on(caller.subscription_by_key::<_, Quiet, String>(
            (),
            "ticks",
            &(),
        ));
        assert!(matches!(end, Err(rspc::TestError::Domain(_))));
        assert!(tracing::Span::current().is_none());
    });
    let events = capture.0.lock().unwrap();
    assert_eq!(
        events.iter().filter(|e| e.contains("inside poll")).count(),
        3,
        "{events:?}"
    );
    for field in [
        "otel.name=ticks",
        "rpc.method=ticks",
        "rpc.system.name=\"rspc\"",
        "rspc.procedure.kind=subscription",
        "rpc.status_code=\"ok\"",
        "rpc.status_code=\"domain_error\"",
        "error.type=\"domain_error\"",
    ] {
        assert!(events.iter().any(|e| e.ends_with(field)), "{events:?}");
    }
    assert!(!events.iter().any(|e| e.contains("otel.status")));
    let mut closed = events.iter().filter(|e| e.contains("subscription closed"));
    let end = closed.next().unwrap();
    assert!(
        end.contains("domain_error") && end.contains("items_emitted=1"),
        "{end}"
    );
    assert!(closed.next().is_none());
    assert!(events.iter().all(|e| e.starts_with("rspc.procedure")
        && !e.contains("input=")
        && !e.contains("result=")));
}

#[test]
fn default_layer_releases_the_span_before_polling_the_stream() {
    tracing::subscriber::with_default(tracing_subscriber::Registry::default(), || {
        let router = Router::<()>::new()
            .subscription("ticks", |_: ()| async {
                assert!(!tracing::Span::current().is_none());
                Ok::<_, String>(futures::stream::once(async {
                    assert!(tracing::Span::current().is_none());
                    Ok::<_, String>(42)
                }))
            })
            .with(rspc_tracing::tracing);
        let caller = TestCaller::new(router).unwrap();
        let items = futures_executor::block_on(caller.subscription_by_key::<_, i32, String>(
            (),
            "ticks",
            &(),
        ))
        .unwrap();
        assert_eq!(items, [42]);
    });
}
