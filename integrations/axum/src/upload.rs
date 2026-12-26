//! Opt-in HTTP uploads. Mount [`route`] separately from the JSON endpoint.
//! The adapter owns the parser. Only [`Stage::commit`] may publish data.

use std::{convert::Infallible, future::Future, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Response, StatusCode, header},
    routing::{MethodRouter, post},
};
use futures_util::{StreamExt, stream};
use multer::{Constraints, Multipart, SizeLimit, bytes::BytesMut};
use rspc::{Failure, middleware::rejection};
use rspc_http::{
    self as http, DEFAULT_RESPONSE_LIMIT, HeaderLookup,
    HeaderLookupResult::{Missing, Single},
    HeaderMapLookup, HttpMapping,
};
use rspc_procedure::{ConcurrencyLimiter, ContextArg, DynOutput, ProcedureError, ResolverError};
use rspc_protocol::{Encoder, Frame};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::timeout;

/// Per-route limits, shared across clones of the router.
#[derive(Clone, Debug)]
pub struct Config {
    /// Exact permitted browser Origin. None rejects all requests with Origin.
    /// Origin-less clients still require authentication and X-Rspc-Upload.
    pub origin: Option<String>,
    pub metadata_bytes: usize,
    pub file_bytes: usize,
    pub total_bytes: usize,
    pub concurrency: usize,
    pub idle_timeout: Duration,
    pub timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            origin: None,
            metadata_bytes: 64 * 1024,
            file_bytes: 16 * 1024 * 1024,
            total_bytes: 17 * 1024 * 1024,
            concurrency: 8,
            idle_timeout: Duration::from_secs(15),
            timeout: Duration::from_secs(120),
        }
    }
}

/// Public errors must match the declared contract. Private failures always
/// produce a fixed internal error without exposing the underlying source.
pub struct Error<E>(ResolverError, std::marker::PhantomData<fn(E)>);

impl<E: Serialize + Send + 'static> Error<E> {
    pub fn public(error: E) -> Self {
        Self(ResolverError::from_value(error), std::marker::PhantomData)
    }

    pub fn internal(source: impl std::error::Error + Send + 'static) -> Self {
        Self(ResolverError::internal(source), std::marker::PhantomData)
    }
}

/// A private, rollback-on-drop write. Cancellation can drop any pending
/// operation, including commit. Keep the cleanup guard armed until publication.
pub trait Stage: Send + 'static {
    type Output: Serialize + Send + Sync;
    type Error: Serialize + Send + 'static;
    fn write(
        &mut self,
        bytes: Bytes,
    ) -> impl Future<Output = Result<(), Error<Self::Error>>> + Send;
    fn commit(self) -> impl Future<Output = Result<Self::Output, Error<Self::Error>>> + Send;
}

type Reply = Response<Vec<u8>>;

fn failure(error: ProcedureError) -> Reply {
    http::frame_response(Frame::error(error, Some(DEFAULT_RESPONSE_LIMIT)))
}

fn failed<E>(error: Error<E>) -> Reply {
    failure(error.0.into())
}

/// Authenticate from headers before polling the body. Begin a private stage
/// after validating the metadata and file header. Panics for zero concurrency or if `H` declares a
/// sensitive `CallContext` without using [`route_with`].
///
/// `authenticate` takes the same [`rspc::CallContext`] argument as a middleware function (`()` for
/// none), and its error reaches the client as the same `middleware_error`.
pub fn route<S, H, C, M, T, X, A, B>(
    config: Config,
    authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
    begin: impl Fn(C, M) -> B + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    H: ContextArg,
    C: Send,
    M: DeserializeOwned + Send,
    T: Stage,
    X: Failure,
    A: Future<Output = Result<C, X>> + Send,
    B: Future<Output = Result<T, Error<T::Error>>> + Send,
{
    route_with(
        config,
        crate::default_file_mapping::<H>(),
        authenticate,
        begin,
    )
}

/// Like [`route`], resolving `H` through a shared [`HttpMapping`].
pub fn route_with<S, H, C, M, T, X, A, B>(
    config: Config,
    mapping: HttpMapping,
    authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
    begin: impl Fn(C, M) -> B + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    H: ContextArg,
    C: Send,
    M: DeserializeOwned + Send,
    T: Stage,
    X: Failure,
    A: Future<Output = Result<C, X>> + Send,
    B: Future<Output = Result<T, Error<T::Error>>> + Send,
{
    let limiter = Arc::new(ConcurrencyLimiter::new(config.concurrency));
    post(move |req: Request| {
        let mapping = mapping.clone();
        let config = config.clone();
        let limiter = Arc::clone(&limiter);
        let authenticate = authenticate.clone();
        let begin = begin.clone();
        async move {
            let run = async {
                let (parts, body) = req.into_parts();
                let headers = HeaderMapLookup(&parts.headers);
                let origin_ok = match headers.lookup_header("origin") {
                    Missing => true,
                    Single(origin) => Some(origin) == config.origin.as_deref(),
                    _ => false,
                };
                if !origin_ok || !matches!(headers.lookup_header("x-rspc-upload"), Single("1")) {
                    return Err(http::forbidden_response());
                }
                let boundary = match headers.lookup_header("content-type") {
                    Single(value) => multer::parse_boundary(value).ok(),
                    _ => None,
                };
                let Some(boundary) = boundary.filter(|b| (1..=70).contains(&b.len())) else {
                    let mut reply = Response::new(
                        br#"{"type":"failure","code":"UnsupportedMediaType","message":"expected multipart/form-data with boundary"}"#.to_vec(),
                    );
                    *reply.status_mut() = StatusCode::UNSUPPORTED_MEDIA_TYPE;
                    reply.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static(http::JSON_CONTENT_TYPE),
                    );
                    return Err(reply);
                };
                let context = mapping
                    .extract_arg::<H>(&parts.headers)
                    .map_err(|(resp, log)| {
                        if let Some(msg) = log {
                            tracing::error!("{msg}");
                        }
                        resp
                    })?;
                let _permit = limiter
                    .try_acquire()
                    .ok_or_else(http::unavailable_response)?;
                let ctx = authenticate(context, parts.headers)
                    .await
                    .map_err(|error| failure(rejection(error)))?;
                let mut output = receive(body, boundary, &config, |meta| begin(ctx, meta)).await?;
                let mut encoder = Encoder::unary(Some(DEFAULT_RESPONSE_LIMIT));
                let frame = encoder
                    .on_next(Some(Ok(DynOutput::new_serialize(&mut output))))
                    .or_else(|| encoder.on_next(None))
                    .ok_or_else(http::internal_error_response)?;
                Ok(http::frame_response(frame))
            };
            let mut reply = timeout(config.timeout, run)
                .await
                .unwrap_or_else(|_| Err(http::timeout_response()))
                .unwrap_or_else(|err| err);
            reply.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(http::JSON_PRIVATE_CACHE_CONTROL),
            );
            reply.map(Body::from)
        }
    })
}

fn malformed() -> Reply {
    http::bad_input_response("invalid multipart upload")
}

fn is_part(field: &multer::Field<'_>, name: &str, file: bool) -> bool {
    field.name() == Some(name)
        && field.file_name().is_some() == file
        && field
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.as_bytes().split(|b| *b == b';').next())
            .is_some_and(|kind| kind.trim_ascii().eq_ignore_ascii_case(b"form-data"))
}

// Multer polls the source before examining buffered data and drains all
// ready frames. Feed it one slice only when parsing actually needs more.
struct Input<S> {
    source: S,
    tx: tokio::sync::mpsc::Sender<Bytes>,
    buffered: usize,
    limit: usize,
}

impl<S: futures_core::Stream<Item = Result<Bytes, Reply>> + Unpin> Input<S> {
    async fn parse<T>(
        &mut self,
        future: impl Future<Output = multer::Result<T>>,
    ) -> Result<T, Reply> {
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                result = &mut future => return result.map_err(|err| match err {
                    multer::Error::FieldSizeExceeded { .. } => http::payload_too_large_response(),
                    _ => malformed(),
                }),
                chunk = self.source.next() => {
                    let bytes = chunk.ok_or_else(malformed)??;
                    self.buffered += bytes.len();
                    if self.buffered > self.limit {
                        return Err(http::payload_too_large_response());
                    }
                    self.tx.try_send(bytes).map_err(|_| http::internal_error_response())?;
                }
            }
        }
    }
}

async fn receive<M: DeserializeOwned, T: Stage, B: Future<Output = Result<T, Error<T::Error>>>>(
    body: Body,
    boundary: String,
    config: &Config,
    begin: impl FnOnce(M) -> B,
) -> Result<T::Output, Reply> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let stream = stream::poll_fn(move |cx| rx.poll_recv(cx).map(|v| v.map(Ok::<_, Infallible>)));
    let mut input = Input {
        source: std::pin::pin!(bounded_body(body, &boundary, config)),
        tx,
        buffered: 0,
        // Bound preamble and unterminated headers independently of file size.
        limit: config.metadata_bytes.saturating_add(64 * 1024),
    };
    let limits = SizeLimit::new()
        .for_field("meta", config.metadata_bytes as u64)
        .for_field("file", config.file_bytes as u64);
    let mut parts =
        Multipart::with_constraints(stream, &boundary, Constraints::new().size_limit(limits));
    let meta = input
        .parse(parts.next_field())
        .await?
        .ok_or_else(malformed)?;
    if !is_part(&meta, "meta", false) {
        return Err(malformed());
    }
    let metadata = serde_json::from_slice(&input.parse(meta.bytes()).await?)
        .map_err(|_| http::bad_input_response("invalid upload metadata"))?;
    let mut file = input
        .parse(parts.next_field())
        .await?
        .ok_or_else(malformed)?;
    if !is_part(&file, "file", true) {
        return Err(malformed());
    }
    let mut stage = begin(metadata).await.map_err(failed)?;
    while let Some(bytes) = input.parse(file.chunk()).await? {
        let len = bytes.len();
        if bytes.is_empty() {
            continue;
        }
        timeout(config.idle_timeout, stage.write(bytes))
            .await
            .map_err(|_| http::timeout_response())?
            .map_err(failed)?;
        input.buffered -= len;
    }
    drop(file);
    if input.parse(parts.next_field()).await?.is_some() {
        return Err(malformed());
    }
    stage.commit().await.map_err(failed)
}

// Multer stops at the closing delimiter. Withhold it until clean HTTP EOF,
// even when the delimiter and optional CRLF straddle transport frames.
fn bounded_body<'a>(
    body: Body,
    boundary: &'a str,
    config: &'a Config,
) -> impl futures_core::Stream<Item = Result<Bytes, Reply>> + 'a {
    async_stream::try_stream! {
        let closing = format!("\r\n--{boundary}--");
        let mut pending = BytesMut::new();
        let mut input = body.into_data_stream();
        let mut total = 0usize;
        let mut deadline = tokio::time::Instant::now() + config.idle_timeout;
        while let Some(frame) = tokio::time::timeout_at(deadline, input.next())
            .await.map_err(|_| http::timeout_response())?
        {
            let mut frame = frame.map_err(|_| malformed())?;
            if frame.is_empty() {
                if tokio::time::Instant::now() >= deadline {
                    Err(http::timeout_response())?;
                }
                tokio::task::yield_now().await;
                continue;
            }
            if frame.len() > config.total_bytes - total {
                Err(http::payload_too_large_response())?;
            }
            while !frame.is_empty() {
                let chunk = frame.split_to(frame.len().min(16 * 1024));
                total += chunk.len();
                pending.extend_from_slice(&chunk);
                if let Some(pos) = memchr::memmem::find(&pending, closing.as_bytes()) {
                    if pending.len() - pos > closing.len() + 2 {
                        Err(malformed())?;
                    }
                    if pos > 0 {
                        yield pending.split_to(pos).freeze();
                    }
                } else if pending.len() >= closing.len() {
                    yield pending.split_to(pending.len() - closing.len() + 1).freeze();
                }
            }
            deadline = tokio::time::Instant::now() + config.idle_timeout;
        }
        if pending.as_ref() != closing.as_bytes()
            && pending.strip_suffix(b"\r\n") != Some(closing.as_bytes()) {
            Err(malformed())?;
        }
        yield pending.freeze();
    }
}

/// A static POST path, limits and public types shared by Axum and the exporter.
///
/// `H` is the [`rspc::CallContext`] argument of the authentication callback and `X` its error.
pub struct Operation<I, O, E, H = (), X = Infallible> {
    pub(crate) path: &'static str,
    pub(crate) config: Config,
    #[allow(clippy::type_complexity)]
    types: std::marker::PhantomData<fn(I, H) -> (O, E, X)>,
}

/// Panics if the path contains non-static or URL-unsafe segments.
pub fn operation<I, O, E>(path: &'static str, config: Config) -> Operation<I, O, E> {
    Operation {
        path: crate::static_path(path),
        config,
        types: std::marker::PhantomData,
    }
}

impl<I, O, E> Operation<I, O, E> {
    /// Declare the [`rspc::CallContext`] argument `H` and authentication rejection error `X`.
    pub fn context<H: ContextArg, X: Failure>(self) -> Operation<I, O, E, H, X> {
        Operation {
            path: self.path,
            config: self.config,
            types: std::marker::PhantomData,
        }
    }
}

impl<I: DeserializeOwned + Send, O, E, H: ContextArg, X: Failure> Operation<I, O, E, H, X> {
    /// Mount with default HTTP context mapping (valid when `H` has no sensitive keys).
    pub fn mount<S, C, T, A, B>(
        &self,
        app: axum::Router<S>,
        authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        begin: impl Fn(C, I) -> B + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        C: Send,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        app.route(self.path, route(self.config.clone(), authenticate, begin))
    }

    /// Mount resolving `H` through a shared [`HttpMapping`].
    pub fn mount_with<S, C, T, A, B>(
        &self,
        app: axum::Router<S>,
        mapping: &HttpMapping,
        authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        begin: impl Fn(C, I) -> B + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        C: Send,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        app.route(
            self.path,
            route_with(self.config.clone(), mapping.clone(), authenticate, begin),
        )
    }
}
