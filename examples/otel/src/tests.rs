#![allow(clippy::unwrap_used, clippy::panic)]
use super::*;
use std::{sync::Mutex, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::StatusCode,
};
use futures_util::stream;
use opentelemetry::trace::{SpanId, SpanKind, Status, TraceId};
use opentelemetry_sdk::{
    metrics::{
        InMemoryMetricExporter,
        data::{AggregatedMetrics, MetricData},
    },
    trace::{InMemorySpanExporter, SpanData},
};
use rspc::{CallOutcome, Procedure, SingleFlightSummary, middleware::Layer};
use serde_json::json;
use tower::ServiceExt;

#[derive(Default)]
struct Events(Mutex<Vec<CallEvent>>);
impl CallObserver for Events {
    fn on_call(&self, event: CallEvent) {
        self.0.lock().unwrap().push(event);
    }
}

struct TestApp {
    router: Router,
    shutdown: rspc_axum::ShutdownHandle,
    spans: InMemorySpanExporter,
    metrics: InMemoryMetricExporter,
    meters: SdkMeterProvider,
    events: Arc<Events>,
    _subscriber: tracing::subscriber::DefaultGuard,
}

impl TestApp {
    // Each current-thread runtime has its own subscriber, including its supervised tasks.
    fn new(ingress: Ingress, full_stream: bool) -> Self {
        let spans = InMemorySpanExporter::default();
        let traces = SdkTracerProvider::builder()
            .with_simple_exporter(spans.clone())
            .build();
        let metrics = InMemoryMetricExporter::default();
        let meters = SdkMeterProvider::builder()
            .with_periodic_exporter(metrics.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(traces.tracer("test")));
        let guard = tracing::subscriber::set_default(subscriber);
        let events = Arc::new(Events::default());
        let (router, shutdown) = app(
            procedures(),
            ingress,
            &meters.meter("test"),
            events.clone(),
            full_stream,
        );
        Self {
            router,
            shutdown,
            spans,
            metrics,
            meters,
            events,
            _subscriber: guard,
        }
    }

    async fn request(&self, req: Request) -> Response {
        self.router.clone().oneshot(req).await.unwrap()
    }

    async fn get(&self, key: &str) -> Response {
        self.request(
            Request::get(format!("/rpc/{key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    fn finished(&self) -> Vec<SpanData> {
        self.spans.get_finished_spans().unwrap()
    }
}

#[derive(rspc::Tag)]
enum Tag {
    Items,
}

fn procedures() -> rspc::Procedures<()> {
    rspc::Router::<()>::new()
        .single_flight(true)
        .procedure(
            "items",
            rspc::query(|_: ()| async { Ok::<_, String>(1) }).reads([Tag::Items]),
        )
        .procedure(
            "count",
            rspc::query(|_: ()| async { Ok::<_, String>(2) }).reads([Tag::Items]),
        )
        .procedure(
            "write",
            rspc::mutation(|_: ()| async {
                tokio::task::yield_now().await;
                tracing::info_span!("db.write").in_scope(|| Ok::<_, String>(()))
            })
            .writes([Tag::Items]),
        )
        .query("input", |_: (), _: u32| async { Ok::<_, String>(()) })
        .query("domain", |_: ()| async {
            Err::<(), _>("rejected".to_string())
        })
        .procedure(
            "denied",
            Procedure::builder::<String>()
                .with(Layer::<(), (), (), String>::map(|_, _| async {
                    Err("denied".into())
                }))
                .query(|_, _: ()| async { Ok(()) }),
        )
        .query("internal", |_: ()| async {
            Err::<(), rspc::Fault<String>>(rspc::internal(std::io::Error::other("private")).into())
        })
        .procedure(
            "slow",
            Procedure::builder::<String>()
                .timeout(Some(Duration::from_millis(1)))
                .query(|_, _: ()| std::future::pending::<Result<(), String>>()),
        )
        .subscription("feed", |_: ()| async {
            Ok::<_, String>(stream::once(async {
                tracing::info_span!("feed.poll").in_scope(|| Ok::<_, String>(1))
            }))
        })
        .subscription("failed", |_: ()| async {
            Err::<stream::Empty<Result<u32, String>>, _>("rejected".to_owned())
        })
        .build()
        .unwrap()
        .0
}

fn post(key: &str, body: serde_json::Value) -> Request {
    Request::post(format!("/rpc/{key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn find<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    let matches: Vec<_> = spans.iter().filter(|s| s.name == name).collect();
    assert_eq!(matches.len(), 1, "expected one {name} span: {spans:?}");
    matches[0]
}

fn child_of(child: &SpanData, parent: &SpanData) {
    assert_eq!(child.parent_span_id, parent.span_context.span_id());
    assert_eq!(
        child.span_context.trace_id(),
        parent.span_context.trace_id()
    );
}

fn assert_rpc(span: &SpanData, kind: &str, outcome: CallOutcome) {
    let attr = |key| {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.to_string())
    };
    assert_eq!(span.span_kind, SpanKind::Internal);
    assert_eq!(attr("rpc.system.name").as_deref(), Some("rspc"));
    assert_eq!(attr("rpc.method").as_deref(), Some(span.name.as_ref()));
    assert_eq!(attr("rspc.procedure.kind").as_deref(), Some(kind));
    assert_eq!(attr("rpc.status_code").as_deref(), Some(outcome.as_str()));
    assert_eq!(
        attr("error.type").as_deref(),
        outcome.is_error().then_some(outcome.as_str())
    );
    match outcome {
        CallOutcome::Internal | CallOutcome::Timeout | CallOutcome::Unavailable => {
            assert!(matches!(span.status, Status::Error { .. }))
        }
        _ => assert_eq!(span.status, Status::Unset),
    }
}

#[tokio::test]
async fn trusted_parent_or_public_link_and_supervised_write() {
    let trace = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
    let parent = SpanId::from_hex("00f067aa0ba902b7").unwrap();
    for ingress in [Ingress::Trusted, Ingress::Public] {
        let app = TestApp::new(ingress, false);
        let mut req = post("write", json!({"input": null}));
        req.headers_mut().insert(
            "traceparent",
            format!("00-{trace}-{parent}-01").parse().unwrap(),
        );
        req.headers_mut()
            .insert("tracestate", "vendor=abc".parse().unwrap());
        assert_eq!(app.request(req).await.status(), StatusCode::OK);
        let spans = app.finished();
        let http = find(&spans, "http.request");
        assert_eq!(http.span_kind, SpanKind::Server);
        match ingress {
            Ingress::Trusted => {
                assert_eq!(http.span_context.trace_id(), trace);
                assert_eq!(http.parent_span_id, parent);
                assert!(http.parent_span_is_remote && http.links.is_empty());
                assert_eq!(http.span_context.trace_state().get("vendor"), Some("abc"));
            }
            Ingress::Public => {
                assert_ne!(http.span_context.trace_id(), trace);
                assert_eq!(http.parent_span_id, SpanId::INVALID);
                assert_eq!(http.links.len(), 1);
                let link = &http.links[0].span_context;
                assert_eq!((link.trace_id(), link.span_id()), (trace, parent));
                assert_eq!(link.trace_state().get("vendor"), Some("abc"));
            }
        }
        let write = find(&spans, "write");
        assert_rpc(write, "mutation", CallOutcome::Ok);
        child_of(write, http);
        child_of(find(&spans, "db.write"), write);
    }
}

#[tokio::test]
async fn server_and_expected_outcomes() {
    let app = TestApp::new(Ingress::Public, false);
    for (name, outcome) in [
        ("items", CallOutcome::Ok),
        ("input", CallOutcome::BadInput),
        ("domain", CallOutcome::DomainError),
        ("denied", CallOutcome::MiddlewareError),
        ("internal", CallOutcome::Internal),
        ("slow", CallOutcome::Timeout),
    ] {
        app.get(name).await;
        assert_rpc(find(&app.finished(), name), "query", outcome);
    }
    app.shutdown.begin_shutdown();
    app.request(post("write", json!({"input":null}))).await;
    assert_rpc(
        find(&app.finished(), "write"),
        "mutation",
        CallOutcome::Unavailable,
    );
}

#[tokio::test]
async fn refresh_waterfall_and_conditional_hits() {
    let app = TestApp::new(Ingress::Public, false);
    let response = app.get("items").await;
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let etag = payload["fresh"]["etag"].as_str().unwrap().to_owned();
    let conditional = Request::get("/rpc/items")
        .header("x-rspc-etag", &etag)
        .body(Body::empty())
        .unwrap();
    app.request(conditional).await;
    app.spans.reset();
    let reply = app
        .request(post(
            "write",
            json!({"input":null, "refresh":[
                {"path":["items"],"input":null,"etag":etag},
                {"path":["count"],"input":null},
                {"path":["unknown"],"input":null}
            ]}),
        ))
        .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let spans = app.finished();
    let group = find(&spans, "rspc.single_flight");
    child_of(group, find(&spans, "write"));
    for (name, count) in [
        ("offered", 3),
        ("refreshed", 2),
        ("unchanged", 1),
        ("skipped", 1),
    ] {
        assert!(
            group
                .attributes
                .contains(&KeyValue::new(name, i64::from(count))),
            "{group:?}"
        );
    }
    for key in ["items", "count"] {
        let read = find(&spans, key);
        child_of(read, group);
        assert!(
            read.attributes
                .contains(&KeyValue::new("rspc.single_flight", true))
        );
        assert_rpc(read, "query", CallOutcome::Ok);
    }
    let events = app.events.0.lock().unwrap();
    assert_eq!(events.len(), 5);
    assert!(!events[0].unchanged && events[1].unchanged);
    let write = events.last().unwrap();
    assert_eq!(
        write.single_flight,
        Some(SingleFlightSummary {
            offered: 3,
            refreshed: 2,
            unchanged: 1,
            skipped: 1
        })
    );
    for read in &events[2..4] {
        assert_eq!(read.parent_trace_id, Some(write.trace_id));
        assert_eq!(read.unchanged, read.key == "items");
    }
}

#[tokio::test]
async fn subscription_setup_and_full_lifetime() {
    for full_stream in [false, true] {
        let app = TestApp::new(Ingress::Public, full_stream);
        app.get("failed").await;
        assert_rpc(
            find(&app.finished(), "failed"),
            "subscription",
            CallOutcome::DomainError,
        );
        let response = app.get("feed").await;
        assert_eq!(
            app.finished().iter().any(|s| s.name == "feed"),
            !full_stream
        );
        assert!(tracing::Span::current().is_none());
        to_bytes(response.into_body(), 1024).await.unwrap();
        let spans = app.finished();
        let feed = find(&spans, "feed");
        assert_rpc(feed, "subscription", CallOutcome::Ok);
        if full_stream {
            child_of(find(&spans, "feed.poll"), feed);
        }
        assert!(tracing::Span::current().is_none());
        app.spans.reset();
        drop(app.get("feed").await);
        assert_rpc(
            find(&app.finished(), "feed"),
            "subscription",
            if full_stream {
                CallOutcome::Cancelled
            } else {
                CallOutcome::Ok
            },
        );
        assert_eq!(
            app.events.0.lock().unwrap().last().unwrap().outcome,
            CallOutcome::Cancelled
        );
    }
}

#[tokio::test]
async fn histogram_and_second_observer_receive_the_same_calls() {
    let app = TestApp::new(Ingress::Public, false);
    app.get("items").await;
    app.get("domain").await;
    app.meters.force_flush().unwrap();
    let batches = app.metrics.get_finished_metrics().unwrap();
    let metric = batches
        .iter()
        .flat_map(|b| b.scope_metrics())
        .flat_map(|s| s.metrics())
        .find(|m| m.name() == "rpc.server.call.duration")
        .unwrap();
    assert_eq!(metric.unit(), "s");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
        panic!("expected f64 histogram")
    };
    let events = app.events.0.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(histogram.data_points().count(), 2);
    for event in events.iter() {
        let method = KeyValue::new("rpc.method", event.key.clone());
        let point = histogram
            .data_points()
            .find(|p| p.attributes().any(|kv| kv == &method))
            .unwrap();
        assert_eq!(point.bounds().collect::<Vec<_>>(), BOUNDS);
        assert_eq!(point.bucket_counts().sum::<u64>(), 1);
        assert_eq!(point.count(), 1);
        assert_eq!(point.sum(), event.duration.as_secs_f64());
        let attrs: Vec<_> = point.attributes().cloned().collect();
        assert!(attrs.contains(&KeyValue::new("rpc.system.name", "rspc")));
        let code = event.outcome.as_str();
        assert!(attrs.contains(&KeyValue::new("rpc.status_code", code)));
        assert_eq!(
            attrs.contains(&KeyValue::new("error.type", code)),
            event.outcome.is_error()
        );
        assert_eq!(attrs.len(), 3 + usize::from(event.outcome.is_error()));
    }
}

#[tokio::test]
async fn file_body_polls_keep_the_route_span_and_release_it_on_drop() {
    use axum::body::Bytes;
    use futures_util::StreamExt;
    use rspc_axum::download::{self, Download, Limits};
    use std::convert::Infallible;

    let app = TestApp::new(Ingress::Public, false);
    let route = download::route(
        Limits {
            max_bytes: 8,
            concurrency: 1.try_into().unwrap(),
            timeout: Duration::from_secs(5),
            allowed_origin: None,
        },
        |(), _| async { Ok::<_, Infallible>(()) },
        |_, fail: bool| async move {
            Ok::<_, String>(Download {
                filename: "file.bin".into(),
                content_type: "application/octet-stream".into(),
                content_length: Some(1),
                stream: stream::once(async move {
                    tracing::info_span!("storage.read").in_scope(|| {
                        if fail {
                            Err(std::io::Error::other("read failed"))
                        } else {
                            Ok(Bytes::from_static(b"x"))
                        }
                    })
                })
                .boxed(),
            })
        },
    );
    let files = Router::new().route("/rpc/files/{id}", route);
    for outcome in [
        CallOutcome::Ok,
        CallOutcome::Internal,
        CallOutcome::Cancelled,
    ] {
        app.spans.reset();
        let req = post(
            "files/42",
            json!({"input":outcome == CallOutcome::Internal}),
        );
        let body = files.clone().oneshot(req).await.unwrap().into_body();
        assert!(app.finished().is_empty());
        if outcome == CallOutcome::Cancelled {
            drop(body);
        } else {
            assert_eq!(to_bytes(body, 8).await.is_ok(), outcome == CallOutcome::Ok);
        }
        let spans = app.finished();
        let download = find(&spans, "/rpc/files/{id}");
        assert_rpc(download, "download", outcome);
        if outcome != CallOutcome::Cancelled {
            child_of(find(&spans, "storage.read"), download);
        }
        assert!(tracing::Span::current().is_none());
    }
}

#[tokio::test]
async fn upload_commit_inherits_the_upload_span() {
    use rspc_axum::upload::{self, Error, Stage};
    struct Pending;
    impl Stage for Pending {
        type Output = ();
        type Error = ();
        async fn write(&mut self, _: axum::body::Bytes) -> Result<(), Error<()>> {
            Ok(())
        }
        async fn commit(self, _: rspc::Deps) -> Result<(), Error<()>> {
            tracing::info_span!("storage.commit").in_scope(|| Ok(()))
        }
    }

    let app = TestApp::new(Ingress::Public, false);
    let route = upload::route(
        upload::Config::default(),
        |(), _| async { Ok::<_, std::convert::Infallible>(()) },
        |(), _: ()| async { Ok(Pending) },
    );
    let files = Router::new().route("/upload", route);
    let req = Request::post("/upload")
        .header("content-type", "multipart/form-data; boundary=abc")
        .header("x-rspc-upload", "1")
        .body(Body::from(concat!(
            "--abc\r\nContent-Disposition: form-data; name=\"meta\"\r\n\r\nnull\r\n",
            "--abc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x\"\r\n\r\nx\r\n--abc--\r\n"
        )))
        .unwrap();
    assert_eq!(files.oneshot(req).await.unwrap().status(), StatusCode::OK);
    let spans = app.finished();
    let upload = find(&spans, "/upload");
    assert_rpc(upload, "upload", CallOutcome::Ok);
    child_of(find(&spans, "storage.commit"), upload);
}
