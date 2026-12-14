//! Type-safe in-process unit testing caller for [`crate::Router`] and [`Procedures`].
//!
//! Lets Rust unit tests invoke queries, mutations, and subscriptions directly without opening TCP
//! sockets, while still enforcing JSON serde round-tripping, procedure-kind checks, `RES-02`
//! single-item semantics, and panic containment.

use std::{
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
};

use rspc_procedure::{
    ContextHeaderFailure, HeaderLookup, HeaderLookupResult, ProcedureError, ProcedureKind,
    Procedures,
};
use serde::{de::DeserializeOwned, Serialize};

use crate::{
    Call, Definition, Invalidation, Mutation, ProcedureRef, Router, RouterBuildError, Subscription,
    Unary,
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
    ContextHeader { status: u16, message: String },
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

impl<TCtx> TestCaller<TCtx> {
    /// Build a [`Router`] and wrap its [`Procedures`] in a [`TestCaller`].
    pub fn new(router: Router<TCtx>) -> Result<Self, Vec<RouterBuildError>> {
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
    pub async fn call<P>(&self, ctx: TCtx, call: Call<P>) -> Result<P::Output, TestError<P::Error>>
    where
        P: Definition<Context = TCtx>,
        P::Kind: Unary,
        P::Input: Serialize,
        P::Output: DeserializeOwned,
        P::Error: DeserializeOwned,
    {
        self.call_with_headers(ctx, call, &[]).await
    }

    /// Like [Self::call], with explicit headers for the context pipeline.
    pub async fn call_with_headers<P>(
        &self,
        ctx: TCtx,
        call: Call<P>,
        headers: &[(&str, &str)],
    ) -> Result<P::Output, TestError<P::Error>>
    where
        P: Definition<Context = TCtx>,
        P::Kind: Unary,
        P::Input: Serialize,
        P::Output: DeserializeOwned,
        P::Error: DeserializeOwned,
    {
        let key = self.registered_key(call.procedure)?;
        self.call_unary(ctx, P::Kind::KIND, key, &call.input, headers)
            .await
    }

    /// Execute a mutation and inspect the hints that would accompany its success response.
    /// Pass an empty slice for a mutation without context headers.
    pub async fn call_with_invalidations<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<Mutation<TCtx, I, O, E>>,
        headers: &[(&str, &str)],
    ) -> Result<(O, Vec<Invalidation>), TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        let mut stream =
            self.start_call(ctx, ProcedureKind::Mutation, key, &call.input, headers)?;
        let hints = stream.take_invalidations();
        let data = Self::finish_unary(stream).await?;
        Ok((data, hints.map(|queue| queue.take()).unwrap_or_default()))
    }

    fn registered_key<P, E>(&self, procedure: ProcedureRef<P>) -> Result<&str, TestError<E>> {
        procedure.key(self.procedures.state()).ok_or_else(|| {
            TestError::NotFound(format!(
                "{} (mount the factory with Router::register)",
                procedure.name
            ))
        })
    }

    /// Collect all items of a finite registered subscription.
    pub async fn collect<I: Serialize, O: DeserializeOwned, E: DeserializeOwned>(
        &self,
        ctx: TCtx,
        call: Call<Subscription<TCtx, I, O, E>>,
    ) -> Result<Vec<O>, TestError<E>> {
        let key = self.registered_key(call.procedure)?;
        self.subscription(ctx, key, &call.input).await
    }

    /// Execute a `query` procedure with typed JSON-roundtripped input, output, and domain error.
    pub async fn query<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
    ) -> Result<TOutput, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        self.call_unary(ctx, ProcedureKind::Query, key, input, &[])
            .await
    }

    /// Execute a `query` procedure with explicit HTTP headers (for testing [`crate::ContextHeader`]).
    pub async fn query_with_headers<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
    ) -> Result<TOutput, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        self.call_unary(ctx, ProcedureKind::Query, key, input, headers)
            .await
    }

    /// Execute a `mutation` procedure with typed JSON-roundtripped input, output, and domain error.
    pub async fn mutation<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
    ) -> Result<TOutput, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        self.call_unary(ctx, ProcedureKind::Mutation, key, input, &[])
            .await
    }

    /// Execute a `mutation` procedure with explicit HTTP headers (for testing [`crate::ContextHeader`]).
    pub async fn mutation_with_headers<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
    ) -> Result<TOutput, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        self.call_unary(ctx, ProcedureKind::Mutation, key, input, headers)
            .await
    }

    /// Execute a `subscription` procedure and collect every `ok` item until clean end-of-stream
    /// or the first terminal error.
    pub async fn subscription<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
    ) -> Result<Vec<TOutput>, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        self.subscription_with_headers(ctx, key, input, &[]).await
    }

    /// Execute a `subscription` procedure with explicit HTTP headers.
    pub async fn subscription_with_headers<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
    ) -> Result<Vec<TOutput>, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        let mut stream = self.start_call(ctx, ProcedureKind::Subscription, key, input, headers)?;
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(out) => {
                    let bytes = serialize_output_checked(out)?;
                    let parsed: TOutput = serde_json::from_slice(&bytes).map_err(|err| {
                        TestError::Internal(format!(
                            "failed to deserialize subscription item into test output type: {err}"
                        ))
                    })?;
                    items.push(parsed);
                }
                Err(err) => return Err(map_procedure_error(err)),
            }
        }
        Ok(items)
    }

    async fn call_unary<TInput, TOutput, TError>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
    ) -> Result<TOutput, TestError<TError>>
    where
        TInput: Serialize,
        TOutput: DeserializeOwned,
        TError: DeserializeOwned,
    {
        let stream = self.start_call(ctx, expected_kind, key, input, headers)?;
        Self::finish_unary(stream).await
    }

    async fn finish_unary<TOutput: DeserializeOwned, TError: DeserializeOwned>(
        mut stream: rspc_procedure::ProcedureStream,
    ) -> Result<TOutput, TestError<TError>> {
        let first = match stream.next().await {
            None => {
                return Err(TestError::Internal(
                    "query or mutation yielded zero items (RES-02)".to_string(),
                ));
            }
            Some(Err(err)) => return Err(map_procedure_error(err)),
            Some(Ok(out)) => serialize_output_checked(out)?,
        };

        // Enforce RES-02: unary streams must finish after exactly one item.
        if stream.next().await.is_some() {
            return Err(TestError::Internal(
                "query or mutation yielded more than one item (RES-02)".to_string(),
            ));
        }

        serde_json::from_slice(&first).map_err(|err| {
            TestError::Internal(format!(
                "failed to deserialize procedure output into test type: {err}"
            ))
        })
    }

    fn start_call<TInput: Serialize, TError: DeserializeOwned>(
        &self,
        ctx: TCtx,
        expected_kind: ProcedureKind,
        key: &str,
        input: &TInput,
        headers: &[(&str, &str)],
    ) -> Result<rspc_procedure::ProcedureStream, TestError<TError>> {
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

        let input_json = serde_json::to_string(input)
            .map_err(|err| TestError::BadInput(format!("failed to serialize test input: {err}")))?;

        let mut stream = {
            let mut de = serde_json::Deserializer::from_str(&input_json);
            procedure.exec_with_deserializer_and_context(ctx, &mut de, parsed_ctx)
        };

        if let Some(err) = stream.take_immediate_error() {
            return Err(map_procedure_error(err));
        }

        Ok(stream)
    }
}

fn serialize_output_checked<E>(
    out: rspc_procedure::DynOutput<'_>,
) -> Result<Vec<u8>, TestError<E>> {
    let Some(ser) = out.as_serialize() else {
        return Err(TestError::Internal(
            "procedure yielded non-serializable output".to_string(),
        ));
    };
    match catch_unwind(AssertUnwindSafe(|| serde_json::to_vec(&ser))) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(TestError::Internal(format!(
            "failed to serialize procedure output: {err}"
        ))),
        Err(payload) => Err(TestError::Internal(format!(
            "Serialize impl panicked: {}",
            format_panic(payload.as_ref())
        ))),
    }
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

fn map_procedure_error<E: DeserializeOwned>(err: ProcedureError) -> TestError<E> {
    match err {
        ProcedureError::Deserialize(de_err) => TestError::BadInput(de_err.to_string()),
        ProcedureError::Middleware(mw_err) => {
            if mw_err.status() >= 500 {
                return TestError::Internal(format!(
                    "middleware returned internal status {}",
                    mw_err.status()
                ));
            }
            let status = if (400..=499).contains(&mw_err.status()) {
                mw_err.status()
            } else {
                422
            };
            match catch_unwind(AssertUnwindSafe(|| serde_json::to_value(mw_err.value()))) {
                Ok(Ok(error)) => TestError::Middleware { status, error },
                Ok(Err(e)) => {
                    TestError::Internal(format!("failed to serialize middleware error: {e}"))
                }
                Err(payload) => TestError::Internal(format!(
                    "middleware error Serialize impl panicked: {}",
                    format_panic(payload.as_ref())
                )),
            }
        }
        ProcedureError::Resolver(res_err) => {
            let bytes = match catch_unwind(AssertUnwindSafe(|| {
                serde_json::to_vec(&res_err.value())
            })) {
                Ok(Ok(b)) => b,
                Ok(Err(e)) => {
                    return TestError::Internal(format!("failed to serialize domain error: {e}"));
                }
                Err(payload) => {
                    return TestError::Internal(format!(
                        "domain error Serialize impl panicked: {}",
                        format_panic(payload.as_ref())
                    ));
                }
            };
            match serde_json::from_slice::<E>(&bytes) {
                Ok(domain) => TestError::Domain(domain),
                Err(e) => TestError::Internal(format!(
                    "failed to deserialize domain error into test type: {e}"
                )),
            }
        }
        ProcedureError::Unwind(payload) => TestError::Internal(format!(
            "procedure panicked: {}",
            format_panic(payload.as_ref())
        )),
        ProcedureError::NotFound => TestError::Internal("procedure not found".to_string()),
        ProcedureError::Downcast(err) => TestError::Internal(err.to_string()),
    }
}

fn format_panic(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}
