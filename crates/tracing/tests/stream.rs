#![allow(clippy::unwrap_used)]

use rspc::{Procedure, Router, TestCaller};
use rspc_tracing::tracing;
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
    use tracing_subscriber::{layer::Context, prelude::*, Registry};

    #[derive(Default, Clone)]
    struct Capture(Arc<Mutex<Vec<String>>>);
    impl tracing_subscriber::Layer<Registry> for Capture {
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
            .with(tracing);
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
