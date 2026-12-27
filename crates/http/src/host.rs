//! The request side of an rspc endpoint without a server, a runtime or a web framework.

use std::borrow::Cow;

use http::{HeaderMap, HeaderValue, Method, Response, header, request::Parts};
use rspc_procedure::{DynInput, PreparedCall, Procedure, ProcedureKind, Procedures};
use rspc_protocol::{Call, Frame};

use crate::{
    BodyReader, Candidate, DEFAULT_BODY_LIMIT, DEFAULT_RESPONSE_LIMIT, HeadDecision, HttpMapping,
    HttpRoutes, SSE_CONTENT_TYPE, SseFrame, apply_context_headers, apply_context_sse_headers,
    apply_resumable_headers, apply_resumable_sse_headers, apply_sse_headers, evaluate_head,
    extract_validator_etag, frame_response, internal_error_response, lookup_procedure,
    normalize_prefix,
};

/// A complete response to send instead of running a procedure.
#[derive(Debug)]
pub struct Rejection {
    pub response: Response<Vec<u8>>,
    /// Private diagnostic. Never include this in a response.
    pub log_error: Option<String>,
}

/// Request body collector bound to its matched procedure so streaming rejections inherit the
/// protocol's `Cache-Control` and `Vary` headers (`CTX-05`, `RESUME-03`).
pub struct HostBody<'a, TCtx> {
    host: &'a HttpHost<TCtx>,
    procedure: &'a Procedure<TCtx>,
    reader: BodyReader,
}

impl<'a, TCtx> HostBody<'a, TCtx> {
    pub fn procedure(&self) -> &'a Procedure<TCtx> {
        self.procedure
    }

    pub fn limit(&self) -> usize {
        self.reader.limit()
    }

    /// Append the next body chunk. Returns a header-decorated `413 PayloadTooLarge` rejection if
    /// the chunk would exceed the limit (`IN-05`, `CTX-05`).
    #[allow(clippy::result_large_err)]
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), Rejection> {
        self.reader.push(chunk).map_err(|mut response| {
            self.host
                .json_headers(response.headers_mut(), &Method::POST, self.procedure);
            Rejection {
                response,
                log_error: None,
            }
        })
    }

    /// Convert a body read I/O failure into a header-decorated `400 BadInput` rejection (`IN-06`).
    pub fn fail_io(self) -> Rejection {
        let mut response = self.reader.fail_io();
        self.host
            .json_headers(response.headers_mut(), &Method::POST, self.procedure);
        Rejection {
            response,
            log_error: None,
        }
    }

    /// Admit the `POST` once its complete body has been pushed.
    #[allow(clippy::result_large_err)]
    pub fn finish(self, headers: &HeaderMap) -> Result<ReadyCall<'a, TCtx>, Rejection> {
        self.host.finish_post(self.procedure, headers, self.reader)
    }
}

/// What to do with a request head.
#[allow(clippy::large_enum_variant)] // Matched once, right where it is returned.
pub enum HostDecision<'a, TCtx> {
    /// Send this and stop. No application code ran.
    Respond(Rejection),
    /// Push the request body into `body`, then call [`HostBody::finish`].
    ReadBody(HostBody<'a, TCtx>),
    /// Build the application context and pass both to [`HttpHost::open`].
    Ready(ReadyCall<'a, TCtx>),
}

/// An admitted call whose [`rspc_procedure::CallContext`] is already parsed.
pub struct ReadyCall<'a, TCtx> {
    pub procedure: &'a Procedure<TCtx>,
    /// Refresh offers of a mutation. A host that ignores them stays correct: clients refetch.
    /// [`rspc_protocol::refresh::Epilogue`] answers them.
    pub candidates: Vec<Candidate>,
    pub max_reads: usize,
    pub timeout_ms: Option<u64>,
    prepared: PreparedCall<TCtx>,
    input: Cow<'static, str>,
    etag: Option<String>,
}

/// Serves [`HttpRoutes`] on any host that can hand over [`http::request::Parts`] and body bytes:
/// Actix, Pingora, a worker runtime or a test.
///
/// It decides what the protocol specifies about a request: routing, methods, content types, body
/// limits, call context, conditional reads, and the `Cache-Control` and `Vary` of every response.
/// The host keeps what depends on its runtime: reading bytes, timers, concurrency limits, panics in
/// its context factory and graceful shutdown. On Tower hosts, use `Endpoint::into_service` of
/// `rspc-axum` instead, which does all of it.
///
/// ```ignore
/// let ready = match host.route(&parts) {
///     HostDecision::Respond(rejection) => return rejection.response,
///     HostDecision::Ready(ready) => ready,
///     HostDecision::ReadBody(mut body) => {
///         while let Some(chunk) = read_chunk().await { body.push(&chunk)?; }
///         body.finish(&parts.headers)?
///     }
/// };
/// let procedure = ready.procedure;
/// match host.open(ready, ctx).await {
///     Ok(call) if procedure.kind() != ProcedureKind::Subscription => {
///         host.respond(call.unary(Some(sleep(timeout))).await, &parts.method, procedure)
///     }
///     Ok(mut call) => {
///         host.sse_headers(&mut headers, &parts.method, procedure);
///         while let Some(frame) = call.next_frame().await { send(HttpHost::<Ctx>::sse_event(frame)).await; }
///     }
///     Err(frame) => host.respond(*frame, &parts.method, procedure),
/// }
/// ```
#[derive(Clone, Debug)]
pub struct HttpHost<TCtx> {
    prefix: String,
    procedures: Procedures<TCtx>,
    mapping: HttpMapping,
    body_limit: usize,
    response_limit: Option<usize>,
}

impl<TCtx> HttpHost<TCtx> {
    /// Serve `routes` below `prefix`, such as `"/rspc"` or `"/"`.
    pub fn new(routes: impl Into<HttpRoutes<TCtx>>, prefix: &str) -> Self {
        let (procedures, mapping) = routes.into().into_parts();
        Self {
            prefix: normalize_prefix(prefix),
            procedures,
            mapping,
            body_limit: DEFAULT_BODY_LIMIT,
            response_limit: Some(DEFAULT_RESPONSE_LIMIT),
        }
    }

    /// Largest accepted request body. Defaults to [`DEFAULT_BODY_LIMIT`].
    pub fn body_limit(mut self, bytes: usize) -> Self {
        self.body_limit = bytes;
        self
    }

    /// Largest response, unless the procedure sets its own. Defaults to [`DEFAULT_RESPONSE_LIMIT`].
    pub fn response_limit(mut self, bytes: Option<usize>) -> Self {
        self.response_limit = bytes;
        self
    }

    pub fn procedures(&self) -> &Procedures<TCtx> {
        &self.procedures
    }

    pub fn mapping(&self) -> &HttpMapping {
        &self.mapping
    }

    /// Decide on a request head (`PROTOCOL.md` ORD-01).
    pub fn route(&self, parts: &Parts) -> HostDecision<'_, TCtx> {
        match evaluate_head(&self.prefix, parts, &self.procedures, self.body_limit) {
            HeadDecision::Respond(mut response) => {
                if let Some(procedure) =
                    lookup_procedure(&self.prefix, parts.uri.path(), &self.procedures)
                {
                    self.json_headers(response.headers_mut(), &parts.method, procedure);
                }
                HostDecision::Respond(Rejection {
                    response,
                    log_error: None,
                })
            }
            HeadDecision::ReadBody { procedure, body } => HostDecision::ReadBody(HostBody {
                host: self,
                procedure,
                reader: body,
            }),
            HeadDecision::Ready {
                procedure,
                raw_json,
            } => match self.ready(procedure, &parts.method, &parts.headers, raw_json) {
                Ok(ready) => HostDecision::Ready(ready),
                Err(rejection) => HostDecision::Respond(rejection),
            },
        }
    }

    /// Admit a `POST` whose complete body is in `body`.
    #[allow(clippy::result_large_err)] // The caller sends it at once.
    pub fn finish_post<'a>(
        &self,
        procedure: &'a Procedure<TCtx>,
        headers: &HeaderMap,
        body: BodyReader,
    ) -> Result<ReadyCall<'a, TCtx>, Rejection> {
        let post = body.finish().map_err(|mut response| {
            self.json_headers(response.headers_mut(), &Method::POST, procedure);
            Rejection {
                response,
                log_error: None,
            }
        })?;
        let ready = self.ready(procedure, &Method::POST, headers, Cow::Owned(post.input))?;
        Ok(ReadyCall {
            candidates: post.candidates,
            max_reads: post.max_reads,
            timeout_ms: post.timeout_ms,
            ..ready
        })
    }

    #[allow(clippy::result_large_err)]
    fn ready<'a>(
        &self,
        procedure: &'a Procedure<TCtx>,
        method: &Method,
        headers: &HeaderMap,
        input: Cow<'static, str>,
    ) -> Result<ReadyCall<'a, TCtx>, Rejection> {
        match self.mapping.prepare(procedure, headers) {
            Ok(prepared) => Ok(ReadyCall {
                procedure,
                candidates: Vec::new(),
                max_reads: 0,
                timeout_ms: None,
                prepared,
                input,
                etag: extract_validator_etag(headers)
                    .filter(|_| procedure.kind() == ProcedureKind::Query),
            }),
            Err((mut response, mut log_error)) => {
                let limit = procedure
                    .policy()
                    .response_limit
                    .unwrap_or(self.response_limit);
                if let Some(limit) = limit
                    && response.body().len() > limit
                {
                    log_error = Some(format!(
                        "context error response ({} bytes) exceeded response limit ({limit} bytes)",
                        response.body().len()
                    ));
                    response = internal_error_response();
                }
                self.json_headers(response.headers_mut(), method, procedure);
                Err(Rejection {
                    response,
                    log_error,
                })
            }
        }
    }

    /// Start the call. An `Err` frame is a failure before any output, which is still a JSON response
    /// with its own status, for subscriptions too. Send it with [`Self::respond`].
    pub async fn open(&self, ready: ReadyCall<'_, TCtx>, ctx: TCtx) -> Result<Call, Box<Frame>> {
        let procedure = ready.procedure;
        let limit = procedure
            .policy()
            .response_limit
            .unwrap_or(self.response_limit);
        let mut stream = ready
            .prepared
            .exec(ctx, DynInput::new_json(ready.input.into_owned()));
        let failed = if procedure.kind() == ProcedureKind::Subscription {
            stream.setup().await.err()
        } else {
            stream.take_immediate_error()
        };
        match failed {
            Some(err) => Err(Box::new(Frame::error(err, limit))),
            None => Ok(
                Call::new_with_etag(stream, procedure.kind(), limit, ready.etag)
                    .resumable(procedure.is_resumable()),
            ),
        }
    }

    /// The JSON response of a unary call, or of a subscription that never started.
    pub fn respond(
        &self,
        frame: Frame,
        method: &Method,
        procedure: &Procedure<TCtx>,
    ) -> Response<Vec<u8>> {
        let mut response = frame_response(frame);
        self.json_headers(response.headers_mut(), method, procedure);
        response
    }

    /// Headers of the event stream of an opened subscription (`SSE-01`, `CTX-05`, `RESUME-03`).
    pub fn sse_headers(
        &self,
        headers: &mut HeaderMap,
        method: &Method,
        procedure: &Procedure<TCtx>,
    ) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(SSE_CONTENT_TYPE),
        );
        apply_sse_headers(headers);
        apply_context_sse_headers(headers, method, &self.mapping, procedure.context());
        if procedure.is_resumable() {
            apply_resumable_sse_headers(headers, method);
        }
    }

    /// One subscription frame as event stream bytes.
    pub fn sse_event(frame: Frame) -> Vec<u8> {
        SseFrame {
            data: frame.json,
            event_id: frame.event_id,
            is_terminal: false,
            log_error: None,
        }
        .into_sse_bytes()
    }

    fn json_headers(&self, headers: &mut HeaderMap, method: &Method, procedure: &Procedure<TCtx>) {
        apply_context_headers(headers, method, &self.mapping, procedure.context());
        if procedure.is_resumable() {
            apply_resumable_headers(headers, method);
        }
    }
}
