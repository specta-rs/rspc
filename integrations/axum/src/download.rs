//! HTTP-only downloads. Mount one [route] per operation outside the JSON procedure router.

use std::{
    future::Future, io, num::NonZeroUsize, panic::AssertUnwindSafe, sync::Arc, time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, Response, header},
    routing::{MethodRouter, any},
};
use futures_core::Stream;
use futures_util::{
    FutureExt, StreamExt,
    stream::{self, BoxStream},
};
use rspc::{Failure, middleware::rejection};
use rspc_http::{self as http, HeaderLookup, HeaderLookupResult, HttpMapping};
use rspc_procedure::telemetry::CallSpan;
use rspc_procedure::{
    CallOutcome, ConcurrencyLimiter, ContextArg, ProcedureError, ProcedureKind, ResolverError,
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::timeout;
use tracing::Instrument;

const JSON_LIMIT: usize = 64 * 1024;

/// Limits shared by all clones of this operation.
#[derive(Clone)]
pub struct Limits {
    pub max_bytes: u64,
    pub concurrency: NonZeroUsize,
    /// Deadline for setup, then for each read from the producer.
    pub timeout: Duration,
    /// Exact browser origin. None accepts only requests without Origin.
    pub allowed_origin: Option<HeaderValue>,
}

/// Open the resource before returning. Produce nonempty chunks of at most 64 KiB.
pub struct Download {
    pub filename: String,
    pub content_type: String,
    pub content_length: Option<u64>,
    pub stream: BoxStream<'static, io::Result<Bytes>>,
}

type Rejection = Response<Vec<u8>>;

fn failure(error: ProcedureError) -> Rejection {
    http::frame_response(rspc_protocol::Frame::error(error, Some(JSON_LIMIT)))
}

/// Authorize before reading input or opening the resource.
/// The body retains the authorization context and admission permit until termination.
///
/// `authorize` takes the same [`rspc::CallContext`] argument as a middleware function (`()` for
/// none), and its error reaches the client as the same `middleware_error`. `E` is the public
/// domain error, sent with status 422. Panics if `H` declares a sensitive `CallContext` without
/// using [`route_with`].
pub fn route<S, H, C, I, M, E, A, F>(
    limits: Limits,
    authorize: impl FnOnce(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
    open: impl FnOnce(Arc<C>, I) -> F + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    H: ContextArg,
    C: Send + Sync + 'static,
    I: DeserializeOwned + Send + 'static,
    M: Failure,
    E: Serialize + Send + 'static,
    A: Future<Output = Result<C, M>> + Send,
    F: Future<Output = Result<Download, E>> + Send,
{
    route_with(limits, crate::default_file_mapping::<H>(), authorize, open)
}

/// Like [`route`], resolving `H` through a shared [`HttpMapping`].
pub fn route_with<S, H, C, I, M, E, A, F>(
    limits: Limits,
    mapping: HttpMapping,
    authorize: impl FnOnce(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
    open: impl FnOnce(Arc<C>, I) -> F + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    H: ContextArg,
    C: Send + Sync + 'static,
    I: DeserializeOwned + Send + 'static,
    M: Failure,
    E: Serialize + Send + 'static,
    A: Future<Output = Result<C, M>> + Send,
    F: Future<Output = Result<Download, E>> + Send,
{
    let limiter = Arc::new(ConcurrencyLimiter::new(limits.concurrency.get()));
    any(move |req: Request| {
        let mapping = mapping.clone();
        let limits = limits.clone();
        let limiter = Arc::clone(&limiter);
        let authorize = authorize.clone();
        let open = open.clone();
        async move {
            let mut call = crate::file_span(&req, "download");
            let span = call.clone();
            let deadline = limits.timeout;
            let setup = async {
                let (parts, body) = req.into_parts();
                if parts.method != Method::POST {
                    return Err(http::method_not_allowed_response(
                        parts.method == Method::HEAD,
                        ProcedureKind::Mutation,
                    ));
                }
                let headers = http::HeaderMapLookup(&parts.headers);
                if !matches!(headers.lookup_header("content-type"), HeaderLookupResult::Single(v)
                    if v.eq_ignore_ascii_case("application/json"))
                {
                    return Err(http::unsupported_media_type_response());
                }
                if parts.headers.contains_key(header::ORIGIN)
                    && !matches!(headers.lookup_header("origin"), HeaderLookupResult::Single(v)
                        if limits.allowed_origin.as_ref().is_some_and(|o| o == v))
                {
                    return Err(http::forbidden_response());
                }
                let context = mapping
                    .extract_arg::<H>(&parts.headers)
                    .map_err(|(resp, log)| {
                        if let Some(msg) = log {
                            tracing::error!("{msg}");
                        }
                        resp
                    })?;
                let permit = limiter
                    .try_acquire()
                    .ok_or_else(http::unavailable_response)?;
                let ctx = authorize(context, parts.headers)
                    .await
                    .map(Arc::new)
                    .map_err(|e| failure(rejection(e)))?;
                let mut reader = http::BodyReader::new(JSON_LIMIT);
                let mut body = body.into_data_stream();
                while let Some(chunk) = body.next().await {
                    let Ok(chunk) = chunk else {
                        return Err(reader.fail_io());
                    };
                    reader.push(&chunk)?;
                }
                let input = serde_json::from_str(&reader.finish()?.input)
                    .map_err(|_| http::bad_input_response("invalid download input"))?;
                let download = open(ctx.clone(), input)
                    .await
                    .map_err(|e| failure(ResolverError::from_value(e).into()))?;
                download.response(limits, (ctx, permit), &mut call).await
            };
            let result = timeout(deadline, AssertUnwindSafe(setup).catch_unwind())
                .instrument(span)
                .await;
            let response = match result {
                Err(_) => Err(http::timeout_response()),
                Ok(Err(_)) => Err(http::internal_error_response()),
                Ok(Ok(response)) => response,
            };
            let mut response = match response {
                Err(err) => {
                    call.finish(crate::endpoint::classify_response(&err));
                    err.map(Body::from)
                }
                Ok(response) => response,
            };
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(http::JSON_PRIVATE_CACHE_CONTROL),
            );
            response
        }
    })
}

fn valid_filename(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !name.starts_with(['.', ' '])
        && !name.ends_with(['.', ' '])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
}

fn valid_media_type(value: &str) -> bool {
    let token = |s: &str| {
        (1..=127).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    value.split_once('/').is_some_and(|(ty, sub)| {
        token(ty)
            && token(sub)
            && sub != "json"
            && !sub.ends_with("+json")
            && value != "text/event-stream"
    })
}

impl Download {
    async fn response(
        mut self,
        limits: Limits,
        guards: impl Send + 'static,
        call: &mut CallSpan,
    ) -> Result<Response<Body>, Rejection> {
        self.content_type.make_ascii_lowercase();
        if !valid_filename(&self.filename)
            || !valid_media_type(&self.content_type)
            || self
                .content_length
                .is_some_and(|len| len > limits.max_bytes)
        {
            return Err(http::internal_error_response());
        }
        // HTTP may complete at Content-Length without polling the body again.
        if self.content_length == Some(0) && self.stream.next().await.is_some() {
            return Err(http::internal_error_response());
        }
        let length = self.content_length;
        let remaining = length.unwrap_or(limits.max_bytes);
        let mut response = Response::builder()
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_TYPE, self.content_type)
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", self.filename),
            );
        if let Some(len) = length {
            response = response.header(header::CONTENT_LENGTH, len);
        }
        let response = response
            .body(())
            .map_err(|_| http::internal_error_response())?;
        if length == Some(0) {
            call.finish(CallOutcome::Ok);
        }
        let state = (self.stream, remaining, guards, call.take());
        let stream = stream::try_unfold(state, move |(mut source, remaining, guards, mut call)| {
            let span = call.clone();
            async move {
                let chunk =
                    next_chunk(&mut source, length.is_some(), remaining, limits.timeout).await;
                match chunk {
                    Ok(Some((bytes, left))) => {
                        if length.is_some() && left == 0 {
                            call.finish(CallOutcome::Ok);
                        }
                        Ok(Some((bytes, (source, left, guards, call))))
                    }
                    Ok(None) => {
                        call.finish(CallOutcome::Ok);
                        Ok(None)
                    }
                    Err(error) => {
                        call.finish(if error.kind() == io::ErrorKind::TimedOut {
                            CallOutcome::Timeout
                        } else {
                            CallOutcome::Internal
                        });
                        Err(error)
                    }
                }
            }
            .instrument(span)
        });
        Ok(response.map(|()| Body::from_stream(stream)))
    }
}

async fn next_chunk(
    source: &mut BoxStream<'static, io::Result<Bytes>>,
    declared: bool,
    remaining: u64,
    idle: Duration,
) -> io::Result<Option<(Bytes, u64)>> {
    if declared && remaining == 0 {
        return Ok(None);
    }
    let Some(bytes) = read(source, idle).await? else {
        return if declared {
            Err(io::ErrorKind::UnexpectedEof.into())
        } else {
            Ok(None)
        };
    };
    let remaining = remaining
        .checked_sub(bytes.len() as u64)
        .ok_or(io::ErrorKind::InvalidData)?;
    // Confirm EOF before yielding the last declared byte, including late I/O failures.
    if declared && remaining == 0 && read(source, idle).await?.is_some() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some((bytes, remaining)))
}

async fn read(
    source: &mut (impl Stream<Item = io::Result<Bytes>> + Unpin),
    idle: Duration,
) -> io::Result<Option<Bytes>> {
    let bytes = timeout(idle, AssertUnwindSafe(source.next()).catch_unwind())
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(|_| io::ErrorKind::Other)?
        .transpose()?;
    if bytes
        .as_ref()
        .is_some_and(|b| b.is_empty() || b.len() > 64 * 1024)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// A static POST path and limits paired with input, domain and authorization types.
///
/// `H` is the [`rspc::CallContext`] argument of the authorization callback.
pub struct Operation<I, E, M, H = ()> {
    pub(crate) path: &'static str,
    pub(crate) limits: Limits,
    #[allow(clippy::type_complexity)]
    types: std::marker::PhantomData<fn(I, H) -> (E, M)>,
}

/// Panics if the path contains non-static or URL-unsafe segments.
pub fn operation<I, E, M>(path: &'static str, limits: Limits) -> Operation<I, E, M> {
    Operation {
        path: crate::static_path(path),
        limits,
        types: std::marker::PhantomData,
    }
}

impl<I, E, M> Operation<I, E, M> {
    /// Declare the [`rspc::CallContext`] argument `H` of the authorization callback.
    pub fn context<H: ContextArg>(self) -> Operation<I, E, M, H> {
        Operation {
            path: self.path,
            limits: self.limits,
            types: std::marker::PhantomData,
        }
    }
}

impl<I, E, M, H> Operation<I, E, M, H>
where
    I: DeserializeOwned + Send + 'static,
    E: Serialize + Send + 'static,
    M: Failure,
    H: ContextArg,
{
    /// Mount the operation with default HTTP context mapping (valid when `H` has no sensitive keys).
    pub fn mount<S, C, A, F>(
        &self,
        app: axum::Router<S>,
        authorize: impl FnOnce(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        open: impl FnOnce(Arc<C>, I) -> F + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        C: Send + Sync + 'static,
        A: Future<Output = Result<C, M>> + Send,
        F: Future<Output = Result<Download, E>> + Send,
    {
        app.route(self.path, route(self.limits.clone(), authorize, open))
    }

    /// Mount resolving `H` through a shared [`HttpMapping`].
    pub fn mount_with<S, C, A, F>(
        &self,
        app: axum::Router<S>,
        mapping: &HttpMapping,
        authorize: impl FnOnce(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        open: impl FnOnce(Arc<C>, I) -> F + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        C: Send + Sync + 'static,
        A: Future<Output = Result<C, M>> + Send,
        F: Future<Output = Result<Download, E>> + Send,
    {
        app.route(
            self.path,
            route_with(self.limits.clone(), mapping.clone(), authorize, open),
        )
    }
}
