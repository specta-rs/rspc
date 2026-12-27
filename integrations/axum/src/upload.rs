//! Opt-in HTTP uploads. Mount [`route`] separately from the JSON endpoint.
//! The adapter owns the parser. Only [`Stage::commit`] may publish data.

use std::{
    convert::Infallible, future::Future, panic::AssertUnwindSafe, pin::Pin, sync::Arc,
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Response, StatusCode, header},
    routing::{MethodRouter, post},
};
use futures_util::{FutureExt, StreamExt, stream};
use multer::{Constraints, Multipart, SizeLimit, bytes::BytesMut};
use rspc::{Deps, Failure, FreshnessScope, Tag, middleware::rejection};
use rspc_http::{
    self as http, DEFAULT_RESPONSE_LIMIT, HeaderLookup,
    HeaderLookupResult::{Missing, Single},
    HeaderMapLookup, HttpMapping, HttpRoutes,
};
use rspc_procedure::{
    ConcurrencyLimiter, ContextArg, ContextEntry, DynInput, ProcedureError, ProcedureKind,
    ProcedureStream, ResolverError, StreamFreshness,
    freshness::{self, ChangeEvent, DEFAULT_MAX_TAGS, FreshnessRuntime},
};
use rspc_protocol::{
    Call, Frame, Outcome,
    refresh::{Candidate, Epilogue, Read, ReadReply, RefreshBudget, RefreshLimits},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use tokio::time::{Instant, timeout, timeout_at};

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
///
/// A commit is a write like any mutation. Record what it changed on [`Deps`], or declare it once
/// with [`Operation::writes`], and the reply carries the same `change` receipt that a mutation
/// sends. A transactional change log works as well: persist [`Deps::pending_change`] in the
/// transaction that publishes the file, then call [`Deps::mark_committed`].
pub trait Stage: Send + 'static {
    type Output: Serialize + Send + Sync + 'static;
    type Error: Serialize + Send + 'static;
    fn write(
        &mut self,
        bytes: Bytes,
    ) -> impl Future<Output = Result<(), Error<Self::Error>>> + Send;
    fn commit(
        self,
        deps: Deps,
    ) -> impl Future<Output = Result<Self::Output, Error<Self::Error>>> + Send;
}

type Reply = Response<Vec<u8>>;

fn respond(mut frame: Frame) -> Reply {
    if let Some(message) = frame.log_error.take() {
        tracing::error!("{message}");
    }
    http::frame_response(frame)
}

fn failure(error: ProcedureError) -> Reply {
    respond(Frame::error(error, Some(DEFAULT_RESPONSE_LIMIT)))
}

/// Answers the refresh offers of one upload. Holds the caller's root context and headers.
type Refresher = Box<
    dyn FnOnce(Offers, ChangeEvent, usize) -> Pin<Box<dyn Future<Output = RefreshBudget> + Send>>
        + Send,
>;
type RefresherOf<C> = Arc<dyn Fn(&C, &HeaderMap) -> Refresher + Send + Sync>;

/// The optional `refresh` part: what a mutation puts next to its `input` (SFM-01).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawOffers<'a> {
    #[serde(borrow)]
    refresh: &'a RawValue,
    #[serde(default, deserialize_with = "deserialize_present_u64")]
    max_reads: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_present_u64")]
    timeout_ms: Option<u64>,
}

fn deserialize_present_u64<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

struct Offers {
    candidates: Vec<Candidate>,
    max_reads: Option<u64>,
    timeout_ms: Option<u64>,
}

impl Offers {
    fn parse(bytes: &[u8]) -> Result<Self, Reply> {
        let raw: RawOffers<'_> = serde_json::from_slice(bytes).map_err(|_| malformed())?;
        if !raw.refresh.get().starts_with('[') {
            return Err(malformed());
        }
        let candidates = Candidate::parse_all(raw.refresh.get()).ok_or_else(malformed)?;
        Ok(Self {
            candidates,
            max_reads: raw.max_reads,
            timeout_ms: raw.timeout_ms,
        })
    }
}

/// SFM-01 allowance for the serialized offers.
const MAX_REFRESH_BYTES: usize = 8192;

type ScopeOf<C> = Arc<dyn Fn(&C) -> Option<FreshnessScope> + Send + Sync>;

/// How the receipts of a route are recorded. By default they carry tags alone.
struct Receipts<C> {
    writes: Vec<String>,
    evicts: Vec<String>,
    runtime: Option<FreshnessRuntime>,
    scope: Option<ScopeOf<C>>,
    refresher: Option<RefresherOf<C>>,
}

impl<C> Default for Receipts<C> {
    fn default() -> Self {
        Self {
            writes: Vec::new(),
            evicts: Vec::new(),
            runtime: None,
            scope: None,
            refresher: None,
        }
    }
}

impl<C> Receipts<C> {
    fn start(&self, principal: &C) -> StreamFreshness {
        let runtime = self.runtime.as_ref();
        let deps = freshness::Deps::with_context(
            runtime.map_or(DEFAULT_MAX_TAGS, |rt| rt.max_tags),
            runtime.and_then(|rt| rt.changelog.clone()),
        );
        if let Some(scope) = self.scope.as_ref().and_then(|scope| scope(principal)) {
            freshness::__private::bind_scope(&deps, scope);
        }
        for tag in &self.writes {
            freshness::__private::push_static_write(&deps, tag.clone());
        }
        for tag in &self.evicts {
            freshness::__private::push_static_evict(&deps, tag.clone());
        }
        StreamFreshness {
            deps,
            runtime: self.runtime.clone(),
            max_age: None,
        }
    }
}

fn failed<E>(error: Error<E>) -> Reply {
    failure(error.0.into())
}

/// Authenticate from headers before polling the body. Begin a private stage
/// after validating the metadata and file header. A callback that unwinds returns
/// a fixed `Internal` response. Panics for zero concurrency or if `H` declares a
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
    C: Send + 'static,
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
    C: Send + 'static,
    M: DeserializeOwned + Send,
    T: Stage,
    X: Failure,
    A: Future<Output = Result<C, X>> + Send,
    B: Future<Output = Result<T, Error<T::Error>>> + Send,
{
    mount_route(config, mapping, Receipts::default(), authenticate, begin)
}

fn mount_route<S, H, C, M, T, X, A, B>(
    config: Config,
    mapping: HttpMapping,
    receipts: Receipts<C>,
    authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
    begin: impl Fn(C, M) -> B + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    H: ContextArg,
    C: Send + 'static,
    M: DeserializeOwned + Send,
    T: Stage,
    X: Failure,
    A: Future<Output = Result<C, X>> + Send,
    B: Future<Output = Result<T, Error<T::Error>>> + Send,
{
    let receipts = Arc::new(receipts);
    let limiter = Arc::new(ConcurrencyLimiter::new(config.concurrency));
    post(move |req: Request| {
        let mapping = mapping.clone();
        let config = config.clone();
        let limiter = Arc::clone(&limiter);
        let receipts = Arc::clone(&receipts);
        let authenticate = authenticate.clone();
        let begin = begin.clone();
        async move {
            let deadline = Instant::now() + config.timeout;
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
                let permit = limiter
                    .try_acquire()
                    .ok_or_else(http::unavailable_response)?;
                let headers = parts.headers.clone();
                let ctx = authenticate(context, parts.headers)
                    .await
                    .map_err(|error| failure(rejection(error)))?;
                let receipt = receipts.start(&ctx);
                let refresher = receipts.refresher.as_ref().map(|of| of(&ctx, &headers));
                let (stage, offers) =
                    receive(body, boundary, &config, |meta| begin(ctx, meta)).await?;
                Ok((permit, receipt, stage, refresher.zip(offers)))
            };
            let mut reply = AssertUnwindSafe(async {
                match timeout_at(deadline, run)
                    .await
                    .unwrap_or_else(|_| Err(http::timeout_response()))
                {
                    Err(reply) => reply,
                    Ok((permit, receipt, stage, refresh)) => {
                        let deps = rspc::freshness::__private::deps(receipt.deps.clone());
                        // From here on this is a mutation: one future that yields one value. The same
                        // driver records its change and keeps the receipt of a committed write, even
                        // if the reply is too large or the deadline passes afterwards.
                        let commit = ProcedureStream::from_future(async move {
                            stage.commit(deps).await.map_err(|error| error.0.into())
                        })
                        .with_freshness(Some(receipt));
                        let limit = Some(DEFAULT_RESPONSE_LIMIT);
                        let mut frame = Call::new(commit, ProcedureKind::Mutation, limit)
                            .unary(Some(tokio::time::sleep_until(deadline)))
                            .await;
                        // The write is over. Optional reads must not hold up the next upload.
                        drop(permit);
                        if frame.outcome == Outcome::Ok
                            && !frame.skip_single_flight
                            && let Some((refresher, offers)) = refresh
                            && let Some(change) = frame.change.clone()
                        {
                            let reads = refresher(offers, change, frame.json.len()).await;
                            frame.attach_refreshed(reads);
                        }
                        respond(frame)
                    }
                }
            })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| http::internal_error_response());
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
) -> Result<(T, Option<Offers>), Reply> {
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
        .for_field("refresh", MAX_REFRESH_BYTES as u64)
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
    let mut offers = None;
    if is_part(&file, "refresh", false) {
        let bytes = input.parse(file.bytes()).await?;
        offers = Some(Offers::parse(&bytes)?);
        file = input
            .parse(parts.next_field())
            .await?
            .ok_or_else(malformed)?;
    }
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
    Ok((stage, offers))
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
    writes: Vec<String>,
    evicts: Vec<String>,
    single_flight: crate::SingleFlight,
    #[allow(clippy::type_complexity)]
    types: std::marker::PhantomData<fn(I, H) -> (O, E, X)>,
}

/// Panics if the path contains non-static or URL-unsafe segments.
pub fn operation<I, O, E>(path: &'static str, config: Config) -> Operation<I, O, E> {
    Operation {
        path: crate::static_path(path),
        config,
        writes: Vec::new(),
        evicts: Vec::new(),
        single_flight: crate::SingleFlight::default(),
        types: std::marker::PhantomData,
    }
}

impl<I, O, E> Operation<I, O, E> {
    /// Declare the [`rspc::CallContext`] argument `H` and authentication rejection error `X`.
    pub fn context<H: ContextArg, X: Failure>(self) -> Operation<I, O, E, H, X> {
        Operation {
            path: self.path,
            config: self.config,
            writes: self.writes,
            evicts: self.evicts,
            single_flight: self.single_flight,
            types: std::marker::PhantomData,
        }
    }
}

impl<I, O, E, H, X> Operation<I, O, E, H, X> {
    /// Tags that every successful upload makes stale, like `.writes(...)` on a mutation.
    pub fn writes<T: Tag>(mut self, tags: impl IntoIterator<Item = T>) -> Self {
        self.writes
            .extend(tags.into_iter().map(|tag| tag.canonical_key()));
        self
    }

    /// Tags whose cached data every successful upload removes, like `.evicts(...)` on a mutation.
    pub fn evicts<T: Tag>(mut self, tags: impl IntoIterator<Item = T>) -> Self {
        self.evicts
            .extend(tags.into_iter().map(|tag| tag.canonical_key()));
        self
    }

    /// Configure inline single-flight read limits for [`Self::mount_single_flight`].
    pub fn single_flight(mut self, limits: crate::SingleFlight) -> Self {
        self.single_flight = limits;
        self
    }

    fn receipts<C>(&self) -> Receipts<C> {
        Receipts {
            writes: self.writes.clone(),
            evicts: self.evicts.clone(),
            ..Receipts::default()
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
        C: Send + 'static,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        self.mount_with(
            app,
            &crate::default_file_mapping::<H>(),
            authenticate,
            begin,
        )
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
        C: Send + 'static,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        app.route(
            self.path,
            mount_route(
                self.config.clone(),
                mapping.clone(),
                self.receipts(),
                authenticate,
                begin,
            ),
        )
    }

    /// Mount next to the router that `routes` serves, sharing its context mapping and its change
    /// log. `scope` picks the partition from the authenticated principal, as
    /// [`rspc::Router::freshness_scope`] does for procedures. Receipts then carry a revision and
    /// reach the change feeds of that partition.
    pub fn mount_scoped<S, TCtx, C, T, A, B>(
        &self,
        app: axum::Router<S>,
        routes: &HttpRoutes<TCtx>,
        scope: impl Fn(&C) -> Option<FreshnessScope> + Send + Sync + 'static,
        authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        begin: impl Fn(C, I) -> B + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        C: Send + 'static,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        let receipts = self.scoped(routes, scope);
        let mapping = routes.mapping().clone();
        let config = self.config.clone();
        app.route(
            self.path,
            mount_route(config, mapping, receipts, authenticate, begin),
        )
    }

    /// Like [`Self::mount_scoped`], and also answer refresh offers in the reply, as a mutation with
    /// `.single_flight(true)` does. `root` builds the router's root context for the same caller.
    /// Each read then runs with its own middleware on the headers of the upload.
    pub fn mount_single_flight<S, TCtx, C, T, A, B>(
        &self,
        app: axum::Router<S>,
        routes: &HttpRoutes<TCtx>,
        scope: impl Fn(&C) -> Option<FreshnessScope> + Send + Sync + 'static,
        root: impl Fn(&C) -> TCtx + Send + Sync + 'static,
        authenticate: impl Fn(H, HeaderMap) -> A + Clone + Send + Sync + 'static,
        begin: impl Fn(C, I) -> B + Clone + Send + Sync + 'static,
    ) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
        TCtx: Clone + Send + Sync + 'static,
        C: Send + 'static,
        T: Stage<Output = O, Error = E>,
        A: Future<Output = Result<C, X>> + Send,
        B: Future<Output = Result<T, Error<E>>> + Send,
    {
        let mut context = Vec::new();
        H::entries(&mut context);
        let reads = Arc::new(Reads {
            routes: routes.clone(),
            context,
            limits: self.single_flight,
            limiter: Arc::new(ConcurrencyLimiter::new(
                self.single_flight.max_concurrent_reads,
            )),
        });
        let receipts = Receipts {
            refresher: Some(Arc::new(move |principal: &C, headers: &HeaderMap| {
                let (reads, root) = (Arc::clone(&reads), root(principal));
                let headers = headers.clone();
                Box::new(move |offers, change, len| {
                    Box::pin(async move { reads.run(root, headers, offers, change, len).await })
                })
            })),
            ..self.scoped(routes, scope)
        };
        let mapping = routes.mapping().clone();
        let config = self.config.clone();
        app.route(
            self.path,
            mount_route(config, mapping, receipts, authenticate, begin),
        )
    }

    fn scoped<TCtx, C>(
        &self,
        routes: &HttpRoutes<TCtx>,
        scope: impl Fn(&C) -> Option<FreshnessScope> + Send + Sync + 'static,
    ) -> Receipts<C> {
        Receipts {
            runtime: routes.procedures().freshness().cloned(),
            scope: Some(Arc::new(scope)),
            ..self.receipts()
        }
    }
}

/// Runs the inline reads of a [`Operation::mount_single_flight`] route.
struct Reads<TCtx> {
    routes: HttpRoutes<TCtx>,
    /// Keys the upload's request carries.
    context: Vec<ContextEntry>,
    limits: crate::SingleFlight,
    limiter: Arc<ConcurrencyLimiter>,
}

impl<TCtx: Clone> Reads<TCtx> {
    async fn run(
        &self,
        root: TCtx,
        headers: HeaderMap,
        offers: Offers,
        change: ChangeEvent,
        reply_len: usize,
    ) -> RefreshBudget {
        let budget = RefreshBudget::new(
            reply_len,
            Some(DEFAULT_RESPONSE_LIMIT),
            self.limits.response_limit,
        );
        let max_reads = offers.max_reads.map_or(self.limits.max_reads, |n| {
            usize::try_from(n).map_or(self.limits.max_reads, |n| n.min(self.limits.max_reads))
        });
        let timeout = offers.timeout_ms.map_or(self.limits.timeout, |ms| {
            Duration::from_millis(ms).min(self.limits.timeout)
        });
        if max_reads == 0 || timeout.is_zero() || self.limits.response_limit == 0 {
            return budget;
        }
        let read = |read: Read<'_, TCtx>| {
            let policy = read.procedure.policy();
            let own = policy
                .response_limit
                .unwrap_or(Some(DEFAULT_RESPONSE_LIMIT));
            let limit = own.map_or(read.budget, |limit| limit.min(read.budget));
            let timeout = policy.timeout.flatten();
            let call = self.routes.mapping().prepare(read.procedure, &headers).ok();
            let call = call.map(|call| {
                let input = DynInput::new_json(read.input.into_owned());
                let stream = call.exec(root.clone(), input);
                Call::new_with_etag(stream, ProcedureKind::Query, Some(limit), read.etag)
            });
            async move {
                match call {
                    Some(call) => call.unary(timeout.map(tokio::time::sleep)).await.into(),
                    None => ReadReply::default(),
                }
            }
        };
        let procedures = self.routes.procedures();
        Epilogue {
            procedures,
            context: &self.context,
            versioned: procedures
                .freshness()
                .is_some_and(|rt| rt.changelog.is_some()),
            change: Some(&change),
            candidates: &offers.candidates,
            skip: false,
            limits: RefreshLimits {
                max_reads,
                concurrency: self.limits.concurrency,
                max_infinite_pages: self.limits.max_infinite_pages,
                response_limit: self.limits.response_limit,
            },
        }
        .run(
            budget,
            || self.limiter.try_acquire(),
            read,
            async {
                tokio::time::sleep(timeout).await;
                "deadline"
            },
            |index, reason, detail| {
                if reason == "read-panicked" {
                    tracing::warn!(
                        target: "rspc::single_flight",
                        index,
                        reason,
                        "single-flight read panicked"
                    );
                } else {
                    tracing::debug!(
                        target: "rspc::single_flight",
                        index,
                        reason,
                        detail,
                        "single-flight read"
                    );
                }
            },
        )
        .await
    }
}
