use std::{
    any::type_name,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde::Deserializer;

use crate::{
    DynInput, ProcedureError, ProcedureKind, ProcedureStream,
    context_header::{
        ContextHeaderFailure, HeaderLookup, ParsedContextHeaders, RegisteredContextHeader,
        parse_context_headers,
    },
};

/// Lock-free, runtime-agnostic concurrency limiter (`PROTOCOL.md` LIM-03).
///
/// Shared via [`Arc`] across all mutations inheriting from the same router or endpoint scope.
#[derive(Debug)]
pub struct ConcurrencyLimiter {
    active: AtomicUsize,
    limit: usize,
}

impl ConcurrencyLimiter {
    /// Create a new limiter allowing at most `limit` concurrent permits.
    ///
    /// # Panics
    ///
    /// Panics if `limit` is zero.
    pub fn new(limit: usize) -> Self {
        assert!(limit > 0, "concurrency limit must be greater than zero");
        Self {
            active: AtomicUsize::new(0),
            limit,
        }
    }

    /// Maximum number of concurrent permits allowed by this limiter.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Number of currently active permits.
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Attempt to acquire a concurrency permit without waiting.
    ///
    /// Returns `None` if `active >= limit`.
    pub fn try_acquire(self: &Arc<Self>) -> Option<ConcurrencyPermit> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= self.limit {
                return None;
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConcurrencyPermit {
                        limiter: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// RAII permit acquired from a [`ConcurrencyLimiter`]. Dropping it releases the concurrency slot.
#[derive(Debug)]
pub struct ConcurrencyPermit {
    limiter: Arc<ConcurrencyLimiter>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Scoped concurrency limit setting for mutations (`PROTOCOL.md` LIM-03).
#[derive(Clone, Debug, Default)]
pub enum ConcurrencyLimit {
    /// Inherit from outer router or transport endpoint.
    #[default]
    Inherit,
    /// Explicitly disable any concurrency cap for this scope.
    Unlimited,
    /// Enforce a concurrency cap shared across all procedures referencing this limiter.
    Limited(Arc<ConcurrencyLimiter>),
}

/// Per-procedure execution policy resolved from router defaults and procedure overrides.
///
/// Each field distinguishes "unset (inherit from outer scope)" from an explicit setting,
/// including explicit opt-outs such as `Some(None)` or `Some(false)`.
#[derive(Clone, Debug, Default)]
pub struct ProcedurePolicy {
    /// Unary execution timeout (`PROTOCOL.md` LIM-01):
    /// `None` = inherit, `Some(Some(d))` = explicit timeout, `Some(None)` = explicitly no timeout.
    pub timeout: Option<Option<Duration>>,
    /// Maximum serialized unary response or SSE frame payload size (`PROTOCOL.md` LIM-02):
    /// `None` = inherit, `Some(Some(n))` = explicit limit, `Some(None)` = explicitly unlimited.
    pub response_limit: Option<Option<usize>>,
    /// Supervised mutation mode (`PROTOCOL.md` CANCEL-01):
    /// `None` = inherit, `Some(true)` = supervised, `Some(false)` = cancel on disconnect.
    pub supervise_mutations: Option<bool>,
    /// Allow this query or invalidating mutation to participate in single-flight reads.
    pub single_flight: Option<bool>,
    /// Concurrent mutation cap (`PROTOCOL.md` LIM-03).
    pub max_concurrent_mutations: ConcurrencyLimit,
}

impl ProcedurePolicy {
    /// Fill any unset fields in `self` from `fallback`, preserving all explicit settings in `self`.
    pub fn or_else_from(&self, fallback: &Self) -> Self {
        Self {
            single_flight: self.single_flight.or(fallback.single_flight),
            timeout: self.timeout.or(fallback.timeout),
            response_limit: self.response_limit.or(fallback.response_limit),
            supervise_mutations: self.supervise_mutations.or(fallback.supervise_mutations),
            max_concurrent_mutations: match &self.max_concurrent_mutations {
                ConcurrencyLimit::Inherit => fallback.max_concurrent_mutations.clone(),
                explicit => explicit.clone(),
            },
        }
    }
}

// TODO: Discuss cancellation safety

type ProcedureHandler<TCtx> = Arc<
    dyn Fn(TCtx, DynInput, ParsedContextHeaders, Option<String>) -> ProcedureStream + Send + Sync,
>;

/// Freshness metadata stored on a built [`Procedure`].
pub struct ProcedureFreshness<TCtx> {
    pub runtime: Option<crate::freshness::FreshnessRuntime>,
    pub scope_extractor: Option<crate::freshness::ScopeExtractor<TCtx>>,
    pub static_reads: Arc<[String]>,
    pub cursor_stepper: Option<crate::freshness::CursorStepper>,
    pub max_age: Option<Duration>,
    pub unversioned: bool,
    pub enabled: bool,
}

impl<TCtx> Default for ProcedureFreshness<TCtx> {
    fn default() -> Self {
        Self {
            runtime: None,
            scope_extractor: None,
            static_reads: Arc::from([]),
            cursor_stepper: None,
            max_age: None,
            unversioned: false,
            enabled: false,
        }
    }
}

impl<TCtx> Clone for ProcedureFreshness<TCtx> {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            scope_extractor: self.scope_extractor.clone(),
            static_reads: Arc::clone(&self.static_reads),
            cursor_stepper: self.cursor_stepper.clone(),
            max_age: self.max_age,
            unversioned: self.unversioned,
            enabled: self.enabled,
        }
    }
}

/// A single type-erased operation that the server can execute.
pub struct Procedure<TCtx> {
    kind: ProcedureKind,
    resumable: bool,
    policy: ProcedurePolicy,
    context_headers: Arc<[RegisteredContextHeader]>,
    canonical_path: Arc<[String]>,
    freshness: ProcedureFreshness<TCtx>,
    handler: ProcedureHandler<TCtx>,

    #[cfg(debug_assertions)]
    handler_name: &'static str,
}

impl<TCtx> Procedure<TCtx> {
    pub fn new<F: Fn(TCtx, DynInput) -> ProcedureStream + Send + Sync + 'static>(
        kind: ProcedureKind,
        handler: F,
    ) -> Self {
        Self::new_with_context_headers(kind, Vec::new(), move |ctx, input, _| handler(ctx, input))
    }

    /// Construct a [`Procedure`] with declared [`RegisteredContextHeader`] extractors.
    pub fn new_with_context_headers<
        F: Fn(TCtx, DynInput, ParsedContextHeaders) -> ProcedureStream + Send + Sync + 'static,
    >(
        kind: ProcedureKind,
        context_headers: Vec<RegisteredContextHeader>,
        handler: F,
    ) -> Self {
        Self::new_with_context_and_scope(kind, context_headers, move |ctx, input, headers, _| {
            handler(ctx, input, headers)
        })
    }

    /// Construct a [`Procedure`] receiving both declared context headers and the pre-extracted
    /// freshness scope so request-scoped `Deps` has its scope before the handler closure runs.
    pub fn new_with_context_and_scope<
        F: Fn(TCtx, DynInput, ParsedContextHeaders, Option<String>) -> ProcedureStream
            + Send
            + Sync
            + 'static,
    >(
        kind: ProcedureKind,
        context_headers: Vec<RegisteredContextHeader>,
        handler: F,
    ) -> Self {
        Self {
            kind,
            resumable: false,
            policy: ProcedurePolicy::default(),
            context_headers: Arc::from(context_headers),
            canonical_path: Arc::from([]),
            freshness: ProcedureFreshness::default(),
            handler: Arc::new(handler),
            #[cfg(debug_assertions)]
            handler_name: type_name::<F>(),
        }
    }

    pub fn kind(&self) -> ProcedureKind {
        self.kind
    }

    /// Mark whether this subscription procedure supports resumable event IDs (`PROTOCOL.md` RESUME-01).
    pub fn with_resumable(mut self, resumable: bool) -> Self {
        self.resumable = resumable && self.kind == ProcedureKind::Subscription;
        self
    }

    /// Whether this procedure is a resumable subscription.
    pub fn is_resumable(&self) -> bool {
        self.resumable
    }

    /// Attach the canonical segmented path (e.g. `["todos", "list"]`) for freshness and SFM matching.
    pub fn with_canonical_path(mut self, path: Vec<String>) -> Self {
        self.canonical_path = Arc::from(path);
        self
    }

    /// Canonical segmented path of this procedure.
    pub fn canonical_path(&self) -> &[String] {
        &self.canonical_path
    }

    /// Attach freshness configuration & metadata to this procedure.
    pub fn with_freshness(mut self, freshness: ProcedureFreshness<TCtx>) -> Self {
        self.freshness = freshness;
        self
    }

    /// Freshness configuration & metadata for this procedure.
    pub fn freshness(&self) -> &ProcedureFreshness<TCtx> {
        &self.freshness
    }

    /// Extract the freshness scope for `ctx` if configured.
    pub fn extract_scope(&self, ctx: &TCtx) -> Option<String> {
        self.freshness.scope_extractor.as_ref().and_then(|f| f(ctx))
    }

    /// Declared context header extractors required or accepted by this procedure in chain order.
    pub fn context_headers(&self) -> &[RegisteredContextHeader] {
        &self.context_headers
    }

    /// Extract and parse all declared context headers from `headers` (`PROTOCOL.md` CTX-03).
    pub fn parse_context_header(
        &self,
        headers: &dyn HeaderLookup,
    ) -> Result<ParsedContextHeaders, ContextHeaderFailure> {
        if self.context_headers.is_empty() {
            return Ok(ParsedContextHeaders::default());
        }
        parse_context_headers(&self.context_headers, headers)
    }

    /// Replace the resolved [`ProcedurePolicy`] on this procedure.
    pub fn with_policy(mut self, policy: ProcedurePolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Resolved execution policy configured on this procedure (from router defaults and procedure
    /// overrides).
    pub fn policy(&self) -> &ProcedurePolicy {
        &self.policy
    }

    /// Attach an explicit unary execution timeout (`Some(dur)`) or opt out of outer timeouts
    /// (`None`).
    ///
    /// # Panics
    ///
    /// Panics if `timeout` is `Some(Duration::ZERO)`.
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        if let Some(dur) = timeout {
            assert!(
                !dur.is_zero(),
                "procedure timeout must be greater than zero"
            );
        }
        self.policy.timeout = Some(timeout);
        self
    }

    /// Attach an explicit serialized response / SSE frame byte limit (`Some(bytes)`) or opt out of
    /// outer limits (`None`).
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is `Some(0)`.
    pub fn with_response_limit(mut self, bytes: Option<usize>) -> Self {
        if let Some(limit) = bytes {
            assert!(limit > 0, "response_limit must be greater than zero");
        }
        self.policy.response_limit = Some(bytes);
        self
    }

    /// Configure whether this mutation runs to completion after a client disconnects.
    pub fn with_supervise_mutations(mut self, enabled: bool) -> Self {
        self.policy.supervise_mutations = Some(enabled);
        self
    }

    /// Configure the mutation concurrency limit on this procedure.
    pub fn with_max_concurrent_mutations(mut self, limit: ConcurrencyLimit) -> Self {
        self.policy.max_concurrent_mutations = limit;
        self
    }

    pub fn exec(&self, ctx: TCtx, input: DynInput) -> ProcedureStream {
        self.exec_with_context_header(ctx, input, ParsedContextHeaders::default())
    }

    pub fn exec_with_context_header(
        &self,
        ctx: TCtx,
        input: DynInput,
        context_headers: ParsedContextHeaders,
    ) -> ProcedureStream {
        let mut scope_for_stream = None;
        let (Ok(mut v) | Err(mut v)) = catch_unwind(AssertUnwindSafe(|| {
            let scope = if self.freshness.enabled {
                self.extract_scope(&ctx)
            } else {
                None
            };
            scope_for_stream = scope.clone();
            (self.handler)(ctx, input, context_headers, scope)
        }))
        .map_err(|err| ProcedureError::Unwind(err).into());
        if self.freshness.enabled {
            v.set_freshness_context(scope_for_stream, None);
        }
        v
    }

    pub fn exec_with_deserializer<'de, D: Deserializer<'de> + Send>(
        &self,
        ctx: TCtx,
        input: D,
    ) -> ProcedureStream {
        self.exec_with_deserializer_and_context(ctx, input, ParsedContextHeaders::default())
    }

    pub fn exec_with_deserializer_and_context<'de, D: Deserializer<'de> + Send>(
        &self,
        ctx: TCtx,
        input: D,
        context_headers: ParsedContextHeaders,
    ) -> ProcedureStream {
        let mut scope_for_stream = None;
        let (Ok(mut v) | Err(mut v)) = catch_unwind(AssertUnwindSafe(|| {
            let scope = if self.freshness.enabled {
                self.extract_scope(&ctx)
            } else {
                None
            };
            scope_for_stream = scope.clone();
            let mut deserializer = <dyn erased_serde::Deserializer>::erase(input);
            let value = DynInput::new_deserializer(&mut deserializer);
            (self.handler)(ctx, value, context_headers, scope)
        }))
        .map_err(|err| ProcedureError::Unwind(err).into());
        if self.freshness.enabled {
            v.set_freshness_context(scope_for_stream, None);
        }
        v
    }

    /// Execute with pre-extracted freshness `scope` and pre-read causal revision `rev`, passing
    /// `scope` into `Deps` before invoking the handler closure and attaching `(scope, rev)` to
    /// the returned stream.
    pub fn exec_with_freshness<'de, D: Deserializer<'de> + Send>(
        &self,
        ctx: TCtx,
        input: D,
        context_headers: ParsedContextHeaders,
        scope: Option<String>,
        rev: Option<String>,
    ) -> ProcedureStream {
        let mut deserializer = <dyn erased_serde::Deserializer>::erase(input);
        let value = DynInput::new_deserializer(&mut deserializer);

        let (Ok(mut stream) | Err(mut stream)) = catch_unwind(AssertUnwindSafe(|| {
            (self.handler)(ctx, value, context_headers, scope.clone())
        }))
        .map_err(|err| ProcedureError::Unwind(err).into());
        if self.freshness.enabled {
            stream.set_freshness_context(scope, rev);
        }
        stream
    }
}

impl<TCtx> Clone for Procedure<TCtx> {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            resumable: self.resumable,
            policy: self.policy.clone(),
            context_headers: Arc::clone(&self.context_headers),
            canonical_path: Arc::clone(&self.canonical_path),
            freshness: self.freshness.clone(),
            handler: self.handler.clone(),
            #[cfg(debug_assertions)]
            handler_name: self.handler_name,
        }
    }
}

impl<TCtx> fmt::Debug for Procedure<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut t = f.debug_tuple("Procedure");
        #[cfg(debug_assertions)]
        let t = t.field(&self.handler_name);
        t.finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn concurrency_limiter_enforces_cap_and_releases_on_drop() {
        let limiter = Arc::new(ConcurrencyLimiter::new(2));
        assert_eq!(limiter.limit(), 2);
        assert_eq!(limiter.active(), 0);

        let p1 = limiter.try_acquire().expect("first permit");
        assert_eq!(limiter.active(), 1);
        let p2 = limiter.try_acquire().expect("second permit");
        assert_eq!(limiter.active(), 2);
        assert!(limiter.try_acquire().is_none());

        drop(p1);
        assert_eq!(limiter.active(), 1);
        let p3 = limiter.try_acquire().expect("third permit after release");
        assert_eq!(limiter.active(), 2);
        assert!(limiter.try_acquire().is_none());

        drop(p2);
        drop(p3);
        assert_eq!(limiter.active(), 0);
    }

    #[test]
    #[should_panic(expected = "concurrency limit must be greater than zero")]
    fn concurrency_limiter_rejects_zero() {
        let _ = ConcurrencyLimiter::new(0);
    }

    #[test]
    fn procedure_policy_or_else_from_preserves_explicit_opt_outs() {
        let outer_limiter = Arc::new(ConcurrencyLimiter::new(10));
        let outer = ProcedurePolicy {
            timeout: Some(Some(Duration::from_secs(30))),
            response_limit: Some(Some(1024)),
            single_flight: Some(true),
            supervise_mutations: Some(true),
            max_concurrent_mutations: ConcurrencyLimit::Limited(Arc::clone(&outer_limiter)),
        };

        let opt_out = ProcedurePolicy {
            timeout: Some(None),
            response_limit: Some(None),
            single_flight: Some(false),
            supervise_mutations: Some(false),
            max_concurrent_mutations: ConcurrencyLimit::Unlimited,
        };
        let resolved = opt_out.or_else_from(&outer);
        assert_eq!(resolved.timeout, Some(None));
        assert_eq!(resolved.response_limit, Some(None));
        assert_eq!(resolved.supervise_mutations, Some(false));
        assert!(matches!(
            resolved.max_concurrent_mutations,
            ConcurrencyLimit::Unlimited
        ));

        let inherited = ProcedurePolicy::default().or_else_from(&outer);
        assert_eq!(inherited.timeout, Some(Some(Duration::from_secs(30))));
        assert_eq!(inherited.response_limit, Some(Some(1024)));
        assert_eq!(inherited.supervise_mutations, Some(true));
        match inherited.max_concurrent_mutations {
            ConcurrencyLimit::Limited(lim) => assert!(Arc::ptr_eq(&lim, &outer_limiter)),
            other => panic!("expected Limited, got {other:?}"),
        }
    }
}
