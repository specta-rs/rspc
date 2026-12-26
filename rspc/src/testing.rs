//! Type-safe in-process unit testing caller for [`crate::Router`] and [`Procedures`].
//!
//! Lets Rust unit tests invoke queries, mutations, and subscriptions directly without opening TCP
//! sockets, while still enforcing JSON serde round-tripping, procedure-kind checks, `RES-02`
//! single-item semantics, and panic containment.

use std::{
    any::TypeId,
    collections::BTreeMap,
    fmt,
    marker::PhantomData,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures_util::{
    Stream, StreamExt, TryStreamExt,
    stream::{FusedStream, Next},
};
use rspc_procedure::{
    CallContext, ContextErrorReason, PrepareError, PreparedCall, ProcedureKind, Procedures,
    freshness::{ChangeEvent, QueryFreshness, tags_hit},
};
use rspc_protocol::{Call as ProtocolCall, Frame, Outcome, format_panic};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    Call, MutationKind, ProcedureRef, ProcedureTarget, QueryKind, Router, RouterBuildError,
    SubscriptionKind, Unary,
};

/// Result of a freshness-aware query invoked through [`TestCaller`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryFreshResult<O> {
    /// Fresh query response carrying decoded data and optional freshness metadata.
    Data {
        data: O,
        fresh: Option<QueryFreshness>,
    },
    /// Conditional `X-Rspc-Etag` match omitting data (`unchanged: true`).
    Unchanged { fresh: Option<QueryFreshness> },
}

impl<O> QueryFreshResult<O> {
    pub fn data(&self) -> Option<&O> {
        match self {
            Self::Data { data, .. } => Some(data),
            Self::Unchanged { .. } => None,
        }
    }

    pub fn into_data(self) -> Option<O> {
        match self {
            Self::Data { data, .. } => Some(data),
            Self::Unchanged { .. } => None,
        }
    }

    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged { .. })
    }

    pub fn fresh(&self) -> Option<&QueryFreshness> {
        match self {
            Self::Data { fresh, .. } | Self::Unchanged { fresh } => fresh.as_ref(),
        }
    }
}

/// Result of a freshness-aware mutation invoked through [`TestCaller`].
#[derive(Debug, Clone)]
pub struct MutationFreshResult<O> {
    /// Decoded mutation output payload.
    pub data: O,
    /// Committed freshness change event emitted by this mutation.
    pub change: Option<ChangeEvent>,
}

/// Outcome of [`TestCaller::verify_invalidation`], comparing a query's output ETag before and
/// after a mutation against the mutation's freshness tags and evictions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidationReport {
    /// True when the query's output ETag changed after the mutation ran.
    pub changed: bool,
    /// True when the mutation's freshness tags or evictions covered the query.
    pub invalidated: bool,
    pub prev_etag: String,
    pub new_etag: String,
    pub query_tags: Vec<String>,
    pub mutation_tags: Vec<String>,
    pub mutation_evicts: Vec<String>,
}

impl InvalidationReport {
    /// True when the query's output changed without any matching tag or eviction.
    pub fn is_missed(&self) -> bool {
        self.changed && !self.invalidated
    }

    /// True when the mutation invalidated the query even though its output stayed identical.
    pub fn is_excess(&self) -> bool {
        !self.changed && self.invalidated
    }
}

/// Error returned by [`TestCaller`] when invoking a procedure in tests.
#[derive(Debug)]
pub enum TestError<E> {
    /// Procedure returned a typed domain error, deserialized into `E`.
    Domain(E),
    /// A middleware [`crate::middleware::Layer`] returned a typed middleware error.
    Middleware {
        status: u16,
        error: Value,
    },
    /// Declared call context was missing, duplicate, unknown, oversized, or rejected.
    BadContext {
        key: Option<String>,
        reason: ContextErrorReason,
        message: String,
    },
    /// No procedure exists at the given key.
    NotFound(String),
    /// Procedure exists, but its [`ProcedureKind`] did not match the called method.
    WrongKind {
        key: String,
        expected: ProcedureKind,
        actual: ProcedureKind,
    },
    /// Input serialization or procedure input deserialization failed (`400 BadInput`).
    BadInput(String),
    Timeout,
    Unavailable,
    /// Framework/internal failure (panic, output/error serialization error, `RES-02` violation,
    /// or test output/error deserialization mismatch).
    Internal(String),
}

impl<E: fmt::Debug> fmt::Display for TestError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => write!(f, "domain error: {err:?}"),
            Self::Middleware { status, error } => {
                write!(f, "middleware error ({status}): {error}")
            }
            Self::BadContext {
                key,
                reason,
                message,
            } => match key {
                Some(key) => write!(f, "bad context '{key}' ({reason:?}): {message}"),
                None => write!(f, "bad context ({reason:?}): {message}"),
            },
            Self::NotFound(key) => write!(f, "procedure not found: {key}"),
            Self::WrongKind {
                key,
                expected,
                actual,
            } => write!(
                f,
                "procedure '{key}' has kind {actual:?}, expected {expected:?}"
            ),
            Self::BadInput(msg) => write!(f, "bad input: {msg}"),
            Self::Timeout => f.write_str("procedure timed out"),
            Self::Unavailable => f.write_str("service unavailable"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl<E: fmt::Debug> std::error::Error for TestError<E> {}

mod item {
    pub trait Sealed: Sized {
        fn decode<E: serde::de::DeserializeOwned>(
            frame: &rspc_protocol::Frame,
        ) -> Result<Self, super::TestError<E>>;
    }
}

/// A subscription item decoded by [`TestCaller`]: plain `T` or [`crate::Tracked<T>`] carrying the
/// frame's optional event ID.
pub trait TestItem: item::Sealed {}
impl<T: item::Sealed> TestItem for T {}

impl<T: DeserializeOwned> item::Sealed for T {
    fn decode<E: DeserializeOwned>(frame: &Frame) -> Result<Self, TestError<E>> {
        decode(frame)
    }
}

impl<T: DeserializeOwned> item::Sealed for crate::Tracked<T> {
    fn decode<E: DeserializeOwned>(frame: &Frame) -> Result<Self, TestError<E>> {
        let id = frame.event_id.clone();
        decode(frame).map(|data| crate::Tracked { id, data })
    }
}

/// A subscription driven by the test. Dropping the handle cancels the call.
#[must_use = "subscriptions only make progress when polled"]
pub struct TestSubscription<O, E> {
    started: Option<Started>,
    marker: PhantomData<fn() -> (O, E)>,
}

impl<O, E> fmt::Debug for TestSubscription<O, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestSubscription")
            .field("closed", &self.started.is_none())
            .finish()
    }
}

impl<O: TestItem, E: DeserializeOwned> Stream for TestSubscription<O, E> {
    type Item = Result<O, TestError<E>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(started) = self.started.as_mut() else {
            return Poll::Ready(None);
        };
        let item = ready!(started.call.poll_next_frame(cx))
            .filter(|frame| frame.outcome != Outcome::Done)
            .map(|frame| O::decode(&frame));
        if !matches!(item, Some(Ok(_))) {
            // A local decoding failure can leave the producer open.
            self.started = None;
        }
        Poll::Ready(item)
    }
}

impl<O: TestItem, E: DeserializeOwned> FusedStream for TestSubscription<O, E> {
    fn is_terminated(&self) -> bool {
        self.started.is_none()
    }
}

impl<O: TestItem, E: DeserializeOwned> TestSubscription<O, E> {
    /// Read one item. After EOF or the first error, further reads return `None`.
    /// Dropping a pending read leaves the subscription open.
    #[allow(clippy::should_implement_trait, reason = "Forwards to StreamExt::next")]
    pub fn next(&mut self) -> Next<'_, Self> {
        StreamExt::next(self)
    }

    /// Collect at most `limit` more items, then cancel without polling again.
    /// A zero limit never polls the producer. Each read can wait indefinitely.
    pub async fn collect_up_to(self, limit: usize) -> Result<Vec<O>, TestError<E>> {
        self.take(limit).try_collect().await
    }
}

/// In-process, runtime-agnostic test caller for an rspc [`Router`] or built [`Procedures`].
pub struct TestCaller<TCtx> {
    procedures: Procedures<TCtx>,
    typed_context: BTreeMap<&'static str, String>,
    raw_context: Vec<(String, String)>,
    last_event_id: Option<String>,
}

impl<TCtx> Clone for TestCaller<TCtx> {
    fn clone(&self) -> Self {
        Self {
            procedures: self.procedures.clone(),
            typed_context: self.typed_context.clone(),
            raw_context: self.raw_context.clone(),
            last_event_id: self.last_event_id.clone(),
        }
    }
}

// Keep the typed and path-based APIs identical for both unary kinds.
macro_rules! unary_caller {
    ($call:ident, $kind:ident, $variant:ident, $by_key:ident) => {
        #[doc = concat!("Execute a registered ", stringify!($call), " through its middleware pipeline.")]
        pub async fn $call<T: ProcedureTarget<$kind, M>, M>(
            &self, ctx: TCtx, target: T, input: T::Input,
        ) -> Result<T::Output, TestError<T::Error>>
        where
            T::Input: Serialize,
            T::Output: DeserializeOwned,
            T::Error: DeserializeOwned,
        {
            self.call(ctx, target.into_ref().at(input)).await
        }

        #[doc = concat!("Call a ", stringify!($call), " by path, including anonymous handlers and malformed inputs.")]
        pub async fn $by_key<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
            &self, ctx: TCtx, key: &str, input: &I,
        ) -> Result<O, TestError<E>> {
            self.call_unary(ctx, ProcedureKind::$variant, key, input).await
        }
    };
}

impl<TCtx> TestCaller<TCtx> {
    /// Build a [`Router`] and wrap its [`Procedures`] in a [`TestCaller`].
    pub fn new<I, const CLOSED: bool>(
        router: Router<TCtx, I, CLOSED>,
    ) -> Result<Self, Vec<RouterBuildError>>
    where
        TCtx: 'static,
    {
        let (procedures, _) = router.build()?;
        Ok(Self::from_procedures(procedures))
    }

    /// Wrap already-built [`Procedures`] in a [`TestCaller`].
    pub fn from_procedures(procedures: Procedures<TCtx>) -> Self {
        Self {
            procedures,
            typed_context: BTreeMap::new(),
            raw_context: Vec::new(),
            last_event_id: None,
        }
    }

    /// Derive a caller that attaches a typed [`CallContext`] value to procedures declaring `C`.
    ///
    /// # Panics
    ///
    /// Panics if no procedure in this router declares `C`.
    #[must_use]
    pub fn with_context<C: CallContext>(&self, raw: impl Into<String>) -> Self {
        let declared = self.procedures.values().any(|proc| {
            proc.context()
                .iter()
                .any(|entry| entry.spec.key == C::KEY && entry.spec.type_id == TypeId::of::<C>())
        });
        assert!(
            declared,
            "CallContext '{}' ({}) is not declared on any procedure in this router",
            C::KEY,
            std::any::type_name::<C>(),
        );
        let mut next = self.clone();
        next.typed_context.insert(C::KEY, raw.into());
        next
    }

    /// Derive a caller with `C` removed from its typed context bindings.
    #[must_use]
    pub fn without_context<C: CallContext>(&self) -> Self {
        let mut next = self.clone();
        next.typed_context.remove(C::KEY);
        next
    }

    /// Derive a caller that forwards verbatim `(key, value)` context pairs to every call,
    /// allowing tests to exercise unknown, duplicate, or oversized context rejections.
    #[must_use]
    pub fn with_raw_context(&self, pairs: &[(&str, &str)]) -> Self {
        let mut next = self.clone();
        next.raw_context = pairs
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        next
    }

    /// Derive a caller that attaches a `Last-Event-ID` resume position to subscription calls.
    #[must_use]
    pub fn with_last_event_id(&self, id: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.last_event_id = Some(id.into());
        next
    }

    /// Borrow the underlying [`Procedures`].
    pub fn procedures(&self) -> &Procedures<TCtx> {
        &self.procedures
    }

    /// Execute a registered query or mutation through its complete middleware pipeline.
    pub async fn call<K: Unary, I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<K, I, O, E>,
    ) -> Result<O, TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.call_unary(ctx, K::KIND, key, &call.input).await
    }

    /// Execute a registered query and inspect its [`QueryFreshness`] metadata and optional ETag
    /// match (`unchanged: true`).
    pub async fn query_fresh<T: ProcedureTarget<QueryKind, M>, M>(
        &self,
        ctx: TCtx,
        target: T,
        input: T::Input,
        expected_etag: Option<&str>,
    ) -> Result<QueryFreshResult<T::Output>, TestError<T::Error>>
    where
        T::Input: Serialize,
        T::Output: DeserializeOwned,
        T::Error: DeserializeOwned,
    {
        let call = target.into_ref().at(input);
        let key = self.registered_key(call.procedure)?;
        self.query_by_key_fresh(ctx, key, &call.input, expected_etag)
            .await
    }

    /// Execute a query by key and inspect its freshness metadata / conditional ETag match.
    pub async fn query_by_key_fresh<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
        expected_etag: Option<&str>,
    ) -> Result<QueryFreshResult<O>, TestError<E>> {
        let frame = self
            .start_call(
                ctx,
                ProcedureKind::Query,
                key,
                input,
                None,
                expected_etag.map(str::to_owned),
            )?
            .finish_frame()
            .await;
        if frame.outcome != Outcome::Ok {
            let _: O = decode(&frame)?;
        }
        if frame.unchanged {
            Ok(QueryFreshResult::Unchanged { fresh: frame.fresh })
        } else {
            Ok(QueryFreshResult::Data {
                data: decode(&frame)?,
                fresh: frame.fresh,
            })
        }
    }

    /// Execute a registered mutation and inspect its committed [`ChangeEvent`].
    pub async fn mutation_fresh<T: ProcedureTarget<MutationKind, M>, M>(
        &self,
        ctx: TCtx,
        target: T,
        input: T::Input,
    ) -> Result<MutationFreshResult<T::Output>, TestError<T::Error>>
    where
        T::Input: Serialize,
        T::Output: DeserializeOwned,
        T::Error: DeserializeOwned,
    {
        let call = target.into_ref().at(input);
        let key = self.registered_key(call.procedure)?;
        self.mutation_by_key_fresh(ctx, key, &call.input).await
    }

    /// Execute a mutation by key and inspect its committed [`ChangeEvent`].
    pub async fn mutation_by_key_fresh<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
    ) -> Result<MutationFreshResult<O>, TestError<E>> {
        let frame = self
            .start_call(ctx, ProcedureKind::Mutation, key, input, None, None)?
            .finish_frame()
            .await;
        let data: O = decode(&frame)?;
        Ok(MutationFreshResult {
            data,
            change: frame.change,
        })
    }

    /// Verify in tests that a mutation's freshness tags or evictions cover any output change
    /// observed on a deterministic query.
    ///
    /// Runs `query`, then `mutation`, then `query` again with `ctx.clone()` and any context bound
    /// on `self` via [`Self::with_context`]. Returns an [`InvalidationReport`] where
    /// [`InvalidationReport::is_missed`] is `true` if the query's serialized output ETag changed
    /// without matching any emitted tag or eviction in a compatible freshness scope.
    pub async fn verify_invalidation<QI, QO, QE, MI, MO, ME>(
        &self,
        ctx: TCtx,
        query: Call<QueryKind, QI, QO, QE>,
        mutation: Call<MutationKind, MI, MO, ME>,
    ) -> Result<InvalidationReport, TestError<Value>>
    where
        TCtx: Clone,
        QI: Serialize,
        QO: DeserializeOwned,
        QE: DeserializeOwned,
        MI: Serialize,
        MO: DeserializeOwned,
        ME: DeserializeOwned,
    {
        let q_key = self.registered_key(query.procedure)?;
        let m_key = self.registered_key(mutation.procedure)?;
        let input = serde_json::to_string(&query.input)
            .map_err(|err| TestError::BadInput(err.to_string()))?;
        let read = async |ctx, json| {
            let frame = self
                .start_call_json::<Value>(ctx, ProcedureKind::Query, q_key, json, None, None)?
                .finish_frame()
                .await;
            let _: Value = decode(&frame)?;
            Ok::<_, TestError<Value>>(match frame.fresh {
                Some(fresh) => (fresh.etag, fresh.tags, fresh.scope),
                None => (
                    rspc_procedure::freshness::compute_etag(frame.json.as_bytes()),
                    Vec::new(),
                    None,
                ),
            })
        };

        let (prev_etag, query_tags, query_scope) = read(ctx.clone(), input.clone()).await?;
        let mutation = self
            .mutation_by_key_fresh::<_, Value, Value>(ctx.clone(), m_key, &mutation.input)
            .await?;
        let (new_etag, _, _) = read(ctx, input).await?;
        let change = mutation.change.unwrap_or_default();
        let scope_matches = match (query_scope.as_deref(), change.scope.as_deref()) {
            (Some(q), Some(m)) => q == m,
            (_, None) => true,
            (None, Some(_)) => false,
        };
        Ok(InvalidationReport {
            changed: prev_etag != new_etag,
            invalidated: scope_matches
                && (tags_hit(&query_tags, &change.tags) || tags_hit(&query_tags, &change.evict)),
            prev_etag,
            new_etag,
            query_tags,
            mutation_tags: change.tags,
            mutation_evicts: change.evict,
        })
    }

    fn registered_key<K, I, O, E, TError>(
        &self,
        procedure: ProcedureRef<K, I, O, E>,
    ) -> Result<&str, TestError<TError>> {
        procedure
            .key(self.procedures.state())
            .ok_or_else(|| TestError::NotFound(procedure.name.to_owned()))
    }

    /// Check registration, resume position, and call context immediately. Context middleware,
    /// typed input decoding, and resolver setup run on the first [`TestSubscription::next`] call.
    pub fn subscribe<I: Serialize, O: TestItem, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<SubscriptionKind, I, O, E>,
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.start_subscription(ctx, key, &call.input, call.last_event_id.as_deref())
    }

    /// Collect all items of a finite registered subscription.
    /// For an open-ended stream, use [Self::subscribe] and [TestSubscription::collect_up_to].
    pub async fn collect<I: Serialize, O: TestItem, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<SubscriptionKind, I, O, E>,
    ) -> Result<Vec<O>, TestError<E>> {
        self.subscribe(ctx, call)?.try_collect().await
    }

    unary_caller!(query, QueryKind, Query, query_by_key);
    unary_caller!(mutation, MutationKind, Mutation, mutation_by_key);

    /// Execute a registered subscription through its middleware pipeline.
    pub async fn subscription<T: ProcedureTarget<SubscriptionKind, M>, M>(
        &self,
        ctx: TCtx,
        target: T,
        input: T::Input,
    ) -> Result<Vec<T::Output>, TestError<T::Error>>
    where
        T::Input: Serialize,
        T::Output: TestItem,
        T::Error: DeserializeOwned,
    {
        self.collect(ctx, target.into_ref().at(input)).await
    }

    /// Execute a `subscription` procedure and collect every `ok` item until clean end-of-stream
    /// or the first terminal error.
    pub async fn subscription_by_key<I: Serialize, O: TestItem, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
    ) -> Result<Vec<O>, TestError<E>> {
        self.subscribe_by_key(ctx, key, input)?.try_collect().await
    }

    /// Open a subscription by path key without collecting it to completion.
    pub fn subscribe_by_key<I: Serialize, O: TestItem, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        self.start_subscription(ctx, key, input, None)
    }

    fn start_subscription<I: Serialize, O: TestItem, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
        call_last_event_id: Option<&str>,
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        let started = self.start_call(
            ctx,
            ProcedureKind::Subscription,
            key,
            input,
            call_last_event_id,
            None,
        )?;
        Ok(TestSubscription {
            started: Some(started),
            marker: PhantomData,
        })
    }

    async fn call_unary<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input: &I,
    ) -> Result<O, TestError<E>> {
        let frame = self
            .start_call(ctx, expected_kind, key, input, None, None)?
            .finish_frame()
            .await;
        decode(&frame)
    }

    fn start_call<TInput: Serialize, TError: DeserializeOwned>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input: &TInput,
        call_last_event_id: Option<&str>,
        expected_etag: Option<String>,
    ) -> Result<Started, TestError<TError>> {
        let input_json = catch_unwind(AssertUnwindSafe(|| serde_json::to_string(input)))
            .map_err(|_| TestError::BadInput("test input serializer panicked".into()))?
            .map_err(|err| TestError::BadInput(err.to_string()))?;
        self.start_call_json(
            ctx,
            expected_kind,
            key,
            input_json,
            call_last_event_id,
            expected_etag,
        )
    }

    fn start_call_json<TError: DeserializeOwned>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input_json: String,
        call_last_event_id: Option<&str>,
        expected_etag: Option<String>,
    ) -> Result<Started, TestError<TError>> {
        let procedure = self
            .procedures
            .get(key)
            .ok_or_else(|| TestError::NotFound(key.to_string()))?;
        if procedure.kind() != expected_kind {
            return Err(TestError::WrongKind {
                key: key.to_string(),
                expected: expected_kind,
                actual: procedure.kind(),
            });
        }

        let prepared = self.prepare_call(procedure, call_last_event_id)?;

        let policy = procedure.policy();
        let permit = rspc_protocol::admit(expected_kind, policy, None)
            .map_err(|_| TestError::Unavailable)?;

        let mut stream = prepared.exec(ctx, crate::DynInput::new_json(input_json));
        let limit = policy
            .response_limit
            .unwrap_or(Some(rspc_protocol::DEFAULT_RESPONSE_LIMIT));
        if expected_kind == ProcedureKind::Subscription
            && let Some(err) = stream.take_immediate_error()
        {
            decode::<(), TError>(&Frame::error(err, limit))?;
        }
        Ok(Started {
            call: ProtocolCall::new_with_etag(stream, expected_kind, limit, expected_etag)
                .resumable(procedure.is_resumable()),
            timeout: policy.timeout.flatten(),
            _permit: permit,
        })
    }

    fn prepare_call<E>(
        &self,
        procedure: &rspc_procedure::Procedure<TCtx>,
        call_last_event_id: Option<&str>,
    ) -> Result<PreparedCall<TCtx>, TestError<E>> {
        let declared = procedure.context();
        let typed = self
            .typed_context
            .iter()
            .filter(|(k, _)| declared.iter().any(|entry| entry.spec.key == **k))
            .map(|(k, v)| (*k, v.as_str()));
        let raw = self
            .raw_context
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()));
        let last_event_id = call_last_event_id.or(self.last_event_id.as_deref());
        procedure
            .prepare(typed.chain(raw), last_event_id)
            .map_err(map_prepare_error)
    }
}

struct Started {
    call: ProtocolCall,
    timeout: Option<std::time::Duration>,
    _permit: Option<rspc_procedure::ConcurrencyPermit>,
}
impl Started {
    async fn finish_frame(self) -> Frame {
        self.call
            .unary(self.timeout.map(futures_timer::Delay::new))
            .await
    }
}

// Decode payloads directly into the requested Rust types, including null and large integers.
fn decode<O: DeserializeOwned, E: DeserializeOwned>(frame: &Frame) -> Result<O, TestError<E>> {
    #[derive(Deserialize)]
    struct Success<T> {
        data: T,
    }
    #[derive(Deserialize)]
    struct Failure<T> {
        error: T,
    }
    #[derive(Deserialize)]
    struct BadInput {
        message: String,
    }
    let invalid =
        |e: serde_json::Error| TestError::Internal(format!("failed to decode test result: {e}"));
    Err(match frame.outcome {
        Outcome::Ok => {
            return serde_json::from_str::<Success<O>>(&frame.json)
                .map(|v| v.data)
                .map_err(invalid);
        }
        Outcome::Domain => TestError::Domain(
            serde_json::from_str::<Failure<E>>(&frame.json)
                .map_err(invalid)?
                .error,
        ),
        Outcome::Middleware(status) => TestError::Middleware {
            status,
            error: serde_json::from_str::<Failure<Value>>(&frame.json)
                .map_err(invalid)?
                .error,
        },
        Outcome::BadInput => TestError::BadInput(
            serde_json::from_str::<BadInput>(&frame.json)
                .map_err(invalid)?
                .message,
        ),
        Outcome::BadContext(_) => {
            #[derive(Deserialize)]
            struct BadContextFrame {
                key: Option<String>,
                reason: ContextErrorReason,
                message: String,
            }
            let parsed = serde_json::from_str::<BadContextFrame>(&frame.json).map_err(invalid)?;
            TestError::BadContext {
                key: parsed.key,
                reason: parsed.reason,
                message: parsed.message,
            }
        }
        Outcome::Timeout => TestError::Timeout,
        Outcome::Unavailable => TestError::Unavailable,
        Outcome::Internal | Outcome::Done => TestError::Internal(
            frame
                .log_error
                .clone()
                .unwrap_or_else(|| "unexpected terminal frame".into()),
        ),
    })
}

fn map_prepare_error<E>(err: PrepareError) -> TestError<E> {
    match err {
        PrepareError::BadContext {
            key,
            reason,
            message,
        } => TestError::BadContext {
            key: key.map(str::to_owned),
            reason,
            message: message.into_owned(),
        },
        PrepareError::BadResume(msg) => TestError::BadInput(msg.to_owned()),
        PrepareError::ParserPanicked { key, payload } => TestError::Internal(format!(
            "call context parser for '{key}' panicked: {}",
            format_panic(payload.as_ref())
        )),
        PrepareError::Internal(msg) => TestError::Internal(msg.to_owned()),
    }
}
