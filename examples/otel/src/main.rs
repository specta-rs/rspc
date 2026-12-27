use std::sync::Arc;

use axum::{
    Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
};
use opentelemetry::{
    KeyValue,
    metrics::{Histogram, Meter, MeterProvider},
    propagation::TextMapPropagator,
    trace::{TraceContextExt, TracerProvider},
};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::{
    metrics::SdkMeterProvider, propagation::TraceContextPropagator, trace::SdkTracerProvider,
};
use rspc_procedure::{CallEvent, CallObserver};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::prelude::*;

#[cfg(test)]
mod tests;

const BOUNDS: &[f64] = &[
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
    5.0, 10.0, 30.0, 60.0,
];

struct Durations(Histogram<f64>);

impl Durations {
    fn new(meter: &Meter) -> Self {
        Self(
            meter
                .f64_histogram("rpc.server.call.duration")
                .with_unit("s")
                .with_boundaries(BOUNDS.to_vec())
                .build(),
        )
    }
}

impl CallObserver for Durations {
    fn on_call(&self, event: CallEvent) {
        let code = event.outcome.as_str();
        let mut attributes = vec![
            KeyValue::new("rpc.system.name", "rspc"),
            KeyValue::new("rpc.method", event.key),
            KeyValue::new("rpc.status_code", code),
        ];
        if event.outcome.is_error() {
            attributes.push(KeyValue::new("error.type", code));
        }
        self.0.record(event.duration.as_secs_f64(), &attributes);
    }
}

/// Set once per listener, never from a client-supplied header.
#[derive(Clone, Copy)]
enum Ingress {
    Public,
    Trusted,
}

async fn trace_http(State(ingress): State<Ingress>, req: Request, next: Next) -> Response {
    let remote = TraceContextPropagator::new().extract_with_context(
        &opentelemetry::Context::new(),
        &HeaderExtractor(req.headers()),
    );
    let span = tracing::info_span!(parent: None, "http.request", otel.kind = "server");
    if remote.span().span_context().is_valid() {
        match ingress {
            Ingress::Trusted => {
                if let Err(error) = span.set_parent(remote) {
                    tracing::warn!(%error, "could not attach trusted parent");
                }
            }
            Ingress::Public => span.add_link(remote.span().span_context().clone()),
        }
    }
    next.run(req).instrument(span).await
}

fn app(
    procedures: rspc::Procedures<()>,
    ingress: Ingress,
    meter: &Meter,
    observer: Arc<dyn CallObserver>,
    full_stream: bool,
) -> (Router, rspc_axum::ShutdownHandle) {
    let (router, shutdown) = rspc_axum::Endpoint::new(procedures, |()| ())
        .supervise_mutations(true)
        .trace_subscription_streams(full_stream)
        .observer(Arc::new(Durations::new(meter)))
        .observer(observer)
        .mount_with_shutdown("/rpc");
    (
        router.layer(middleware::from_fn_with_state(ingress, trace_http)),
        shutdown,
    )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let traces = SdkTracerProvider::builder()
        .with_simple_exporter(opentelemetry_stdout::SpanExporter::default())
        .build();
    let metrics = SdkMeterProvider::builder()
        .with_periodic_exporter(opentelemetry_stdout::MetricExporter::default())
        .build();
    tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(traces.tracer("rspc-example")))
        .init();

    let (procedures, _) = rspc::Router::<()>::new()
        .query("version", |_: ()| async { Ok::<_, String>(1) })
        .mutation("echo", |_: (), value: String| async move {
            Ok::<_, String>(value)
        })
        .build()
        .map_err(|errors| format!("{errors:?}"))?;
    let ingress = if std::env::args().any(|arg| arg == "--trusted") {
        Ingress::Trusted
    } else {
        Ingress::Public
    };
    let (router, shutdown) = app(
        procedures,
        ingress,
        &metrics.meter("rspc-example"),
        Arc::new(rspc_tracing::TracingObserver),
        false,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:4000").await?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.shutdown().await;
        })
        .await?;
    metrics.shutdown()?;
    traces.shutdown()?;
    Ok(())
}
