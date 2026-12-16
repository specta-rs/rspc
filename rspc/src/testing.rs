//! Type-safe in-process unit testing caller for [`crate::Router`] and [`Procedures`].
//!
//! Lets Rust unit tests invoke queries, mutations, and subscriptions directly without opening TCP
//! sockets, while still enforcing JSON serde round-tripping, procedure-kind checks, `RES-02`
//! single-item semantics, and panic containment.

use std::{
    fmt,
    marker::PhantomData,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    task::{ready, Context, Poll},
};

use futures_util::{
    stream::{FusedStream, Next},
    Stream, StreamExt, TryStreamExt,
};
use rspc_procedure::{
    ContextHeaderFailure, HeaderLookup, HeaderLookupResult, ProcedureKind, Procedures,
};
use rspc_protocol::{format_panic, Call as ProtocolCall, Frame, Outcome};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{
    Call, Invalidation, MutationKind, ProcedureRef, ProcedureTarget, QueryKind, Router,
    RouterBuildError, SubscriptionKind, Unary,
};

/// Error returned by [`TestCaller`] when invoking a procedure in tests.
#[derive(Debug)]
pub enum TestError<E> {
    /// Procedure returned a typed domain error, deserialized into `E`.
    Domain(E),
    /// A middleware [`crate::middleware::Layer`] returned a typed middleware error.
    Middleware {
        status: u16,
        error: serde_json::Value,
    },
    /// Declared context header was missing, duplicate, or rejected (`401`/`400`).
    ContextHeader {
        status: u16,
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
            Self::ContextHeader { status, message } => {
                write!(f, "context header error ({status}): {message}")
            }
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

struct SliceHeaderLookup<'a>(&'a [(&'a str, &'a str)]);

impl HeaderLookup for SliceHeaderLookup<'_> {
    fn lookup_header(&self, name: &str) -> HeaderLookupResult<'_> {
        let mut found: Option<&str> = None;
        for &(k, v) in self.0 {
            if k.eq_ignore_ascii_case(name) {
                if found.is_some() {
                    return HeaderLookupResult::Duplicate;
                }
                found = Some(v);
            }
        }
        match found {
            Some(v) => HeaderLookupResult::Single(v),
            None => HeaderLookupResult::Missing,
        }
    }
}

impl<E: fmt::Debug> std::error::Error for TestError<E> {}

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

impl<O: DeserializeOwned, E: DeserializeOwned> Stream for TestSubscription<O, E> {
    type Item = Result<O, TestError<E>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(started) = self.started.as_mut() else {
            return Poll::Ready(None);
        };
        let item = ready!(started.call.poll_next_frame(cx))
            .filter(|frame| frame.outcome != Outcome::Done)
            .map(|frame| decode(&frame));
        if !matches!(item, Some(Ok(_))) {
            // A local decoding failure can leave the producer open.
            self.started = None;
        }
        Poll::Ready(item)
    }
}

impl<O: DeserializeOwned, E: DeserializeOwned> FusedStream for TestSubscription<O, E> {
    fn is_terminated(&self) -> bool {
        self.started.is_none()
    }
}

impl<O: DeserializeOwned, E: DeserializeOwned> TestSubscription<O, E> {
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
}

impl<TCtx> Clone for TestCaller<TCtx> {
    fn clone(&self) -> Self {
        Self {
            procedures: self.procedures.clone(),
        }
    }
}

// Keep the typed and path-based APIs identical for both unary kinds.
macro_rules! unary_caller {
    ($call:ident, $kind:ident, $variant:ident, $by_key:ident, $with_headers:ident) => {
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
            self.call_unary(ctx, ProcedureKind::$variant, key, input, &[]).await
        }

        #[doc = concat!("Execute a ", stringify!($call), " with explicit HTTP headers.")]
        pub async fn $with_headers<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
            &self, ctx: TCtx, key: &str, input: &I, headers: &[(&str, &str)],
        ) -> Result<O, TestError<E>> {
            self.call_unary(ctx, ProcedureKind::$variant, key, input, headers).await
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
        Ok(Self { procedures })
    }

    /// Wrap already-built [`Procedures`] in a [`TestCaller`].
    pub fn from_procedures(procedures: Procedures<TCtx>) -> Self {
        Self { procedures }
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
        self.call_with_headers(ctx, call, &[]).await
    }

    /// Like [Self::call], with explicit headers for the context pipeline.
    pub async fn call_with_headers<
        K: Unary,
        I: Serialize,
        O: DeserializeOwned,
        E: DeserializeOwned,
    >(
        &self,
        ctx: TCtx,
        call: Call<K, I, O, E>,
        headers: &[(&str, &str)],
    ) -> Result<O, TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.call_unary(ctx, K::KIND, key, &call.input, headers)
            .await
    }

    /// Execute a mutation and inspect the hints that would accompany its success response.
    /// Pass an empty slice for a mutation without context headers.
    pub async fn call_with_invalidations<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<MutationKind, I, O, E>,
        headers: &[(&str, &str)],
    ) -> Result<(O, Vec<Invalidation>), TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.start_call(ctx, ProcedureKind::Mutation, key, &call.input, headers)?
            .finish()
            .await
    }

    fn registered_key<K, I, O, E>(
        &self,
        procedure: ProcedureRef<K, I, O, E>,
    ) -> Result<&str, TestError<E>> {
        procedure
            .key(self.procedures.state())
            .ok_or_else(|| TestError::NotFound(procedure.name.to_owned()))
    }

    /// Check registration, headers and input immediately. Async middleware and
    /// resolver setup run on the first [`TestSubscription::next`] call.
    pub fn subscribe<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<SubscriptionKind, I, O, E>,
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        self.subscribe_with_headers(ctx, call, &[])
    }

    /// Like [Self::subscribe], with explicit headers for the context pipeline.
    pub fn subscribe_with_headers<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<SubscriptionKind, I, O, E>,
        headers: &[(&str, &str)],
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.start_subscription(ctx, key, &call.input, headers)
    }

    /// Collect all items of a finite registered subscription.
    /// For an open-ended stream, use [Self::subscribe] and [TestSubscription::collect_up_to].
    pub async fn collect<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<SubscriptionKind, I, O, E>,
    ) -> Result<Vec<O>, TestError<E>> {
        self.subscribe(ctx, call)?.try_collect().await
    }

    unary_caller!(query, QueryKind, Query, query_by_key, query_with_headers);
    unary_caller!(
        mutation,
        MutationKind,
        Mutation,
        mutation_by_key,
        mutation_with_headers
    );

    /// Execute a registered subscription through its middleware pipeline.
    pub async fn subscription<T: ProcedureTarget<SubscriptionKind, M>, M>(
        &self,
        ctx: TCtx,
        target: T,
        input: T::Input,
    ) -> Result<Vec<T::Output>, TestError<T::Error>>
    where
        T::Input: Serialize,
        T::Output: DeserializeOwned,
        T::Error: DeserializeOwned,
    {
        self.collect(ctx, target.into_ref().at(input)).await
    }

    /// Execute a `subscription` procedure and collect every `ok` item until clean end-of-stream
    /// or the first terminal error.
    pub async fn subscription_by_key<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
    ) -> Result<Vec<O>, TestError<E>> {
        self.subscription_with_headers(ctx, key, input, &[]).await
    }

    /// Execute a `subscription` procedure with explicit HTTP headers.
    pub async fn subscription_with_headers<
        I: Serialize,
        O: DeserializeOwned,
        E: DeserializeOwned,
    >(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
        headers: &[(&str, &str)],
    ) -> Result<Vec<O>, TestError<E>> {
        self.start_subscription(ctx, key, input, headers)?
            .try_collect()
            .await
    }

    fn start_subscription<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &I,
        headers: &[(&str, &str)],
    ) -> Result<TestSubscription<O, E>, TestError<E>> {
        let started = self.start_call(ctx, ProcedureKind::Subscription, key, input, headers)?;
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
        headers: &[(&str, &str)],
    ) -> Result<O, TestError<E>> {
        self.start_call(ctx, expected_kind, key, input, headers)?
            .finish()
            .await
            .map(|(data, _)| data)
    }

    fn start_call<TInput: Serialize, TError: DeserializeOwned>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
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

        let parsed_ctx = procedure
            .parse_context_header(&SliceHeaderLookup(headers))
            .map_err(map_context_header_failure)?;

        let policy = procedure.policy();
        let permit = rspc_protocol::admit(expected_kind, policy, None)
            .map_err(|_| TestError::Unavailable)?;
        let input_json = catch_unwind(AssertUnwindSafe(|| serde_json::to_string(input)))
            .map_err(|_| TestError::BadInput("test input serializer panicked".into()))?
            .map_err(|err| TestError::BadInput(err.to_string()))?;
        let mut de = serde_json::Deserializer::from_str(&input_json);
        let mut stream = procedure.exec_with_deserializer_and_context(ctx, &mut de, parsed_ctx);
        let limit = policy
            .response_limit
            .unwrap_or(Some(rspc_protocol::DEFAULT_RESPONSE_LIMIT));
        // Reject synchronous setup failures without polling for the first event.
        if expected_kind == ProcedureKind::Subscription {
            if let Some(err) = stream.take_immediate_error() {
                decode::<(), TError>(&Frame::error(err, limit))?;
            }
        }
        Ok(Started {
            call: ProtocolCall::new(stream, expected_kind, limit),
            timeout: policy.timeout.flatten(),
            _permit: permit,
        })
    }
}

struct Started {
    call: ProtocolCall,
    timeout: Option<std::time::Duration>,
    _permit: Option<rspc_procedure::ConcurrencyPermit>,
}
impl Started {
    async fn finish<O: DeserializeOwned, E: DeserializeOwned>(
        self,
    ) -> Result<(O, Vec<Invalidation>), TestError<E>> {
        let frame = self
            .call
            .unary(self.timeout.map(futures_timer::Delay::new))
            .await;
        Ok((decode(&frame)?, frame.invalidations))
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
                .map_err(invalid)
        }
        Outcome::Domain => TestError::Domain(
            serde_json::from_str::<Failure<E>>(&frame.json)
                .map_err(invalid)?
                .error,
        ),
        Outcome::Middleware(status) => TestError::Middleware {
            status,
            error: serde_json::from_str::<Failure<serde_json::Value>>(&frame.json)
                .map_err(invalid)?
                .error,
        },
        Outcome::BadInput => TestError::BadInput(
            serde_json::from_str::<BadInput>(&frame.json)
                .map_err(invalid)?
                .message,
        ),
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

fn map_context_header_failure<E>(failure: ContextHeaderFailure) -> TestError<E> {
    match failure {
        ContextHeaderFailure::Rejected(err) => {
            if err.status() >= 500 {
                TestError::Internal(format!(
                    "context header parser returned {}: {}",
                    err.status(),
                    err.message()
                ))
            } else {
                TestError::ContextHeader {
                    status: err.status().max(400),
                    message: err.message().to_string(),
                }
            }
        }
        ContextHeaderFailure::Panicked(payload) => TestError::Internal(format!(
            "context header parser panicked: {}",
            format_panic(payload.as_ref())
        )),
    }
}
