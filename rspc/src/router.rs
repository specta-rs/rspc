use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    panic::Location,
    sync::Arc,
    time::Duration,
};

use specta::Types as SpectaTypes;

use rspc_procedure::{
    ProcedureFreshness, ProcedurePolicy, Procedures, RegisteredContextHeader,
    freshness::{DEFAULT_MAX_TAGS, FreshnessRuntime, normalize_and_collapse_tags},
    is_reserved_header_name, is_valid_context_key, is_valid_header_name,
};

use crate::{
    ProcedureKind, ProcedureMeta, State, Types,
    freshness::{Freshness, FreshnessScope},
    handler::Shape,
    middleware::RouterLayer,
    procedure::{BindHandler, BoundFreshness, ErasedProcedure, ProcedureType, SetupHook},
    reference::Targets,
    types::TypesOrType,
};

type RouterSetup = Box<dyn FnOnce(&mut State)>;

/// A group of procedures. `Router<Request, User>` receives a `Request` and
/// supplies a `User` to its handlers. `Router<Request>` uses the same context
/// for both. See [crate::middleware] for reusable router functions.
#[must_use]
pub struct Router<TCtx = (), I = TCtx, const CLOSED: bool = false> {
    // Compose middleware once during registration. Built procedures own their
    // individual layers and never call this closure during a request.
    wrap: Box<dyn Fn(ErasedProcedure<I>) -> ErasedProcedure<TCtx>>,
    setup: Vec<RouterSetup>,
    procedures: BTreeMap<Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>,
    errors: Vec<RouterBuildError>,
    policy: ProcedurePolicy,
    freshness: Option<(FreshnessRuntime, Location<'static>)>,
    // Keep the declaration site for diagnostics even when a group has no routes.
    scope_declaration: Option<&'static Location<'static>>,
}

/// A group closed by [Router::with]. Mount it on a parent to add siblings.
pub type LayeredRouter<C = ()> = Router<C, C, true>;

impl<TCtx> Default for Router<TCtx> {
    fn default() -> Self {
        Self {
            wrap: Box::new(|p| p),
            setup: Default::default(),
            procedures: Default::default(),
            errors: vec![],
            policy: ProcedurePolicy::default(),
            freshness: None,
            scope_declaration: None,
        }
    }
}

impl<TCtx, I> Router<TCtx, I> {
    /// Add middleware in request order, before registering any procedures.
    /// Accepts an async function taking the context and optionally a typed
    /// context header, or a factory returning a [crate::middleware::Layer].
    /// Each layer supplies the context for the next layer or handler.
    ///
    /// Calling this after mounting a procedure produces [RouterBuildError::LateLayer]
    /// during [Self::compile] or [Self::build]. Use [Self::with] to wrap an existing group.
    ///
    /// ```
    /// use rspc::Router;
    /// async fn login(id: Option<u32>) -> Result<u32, String> {
    ///     id.ok_or_else(|| "sign in first".to_owned())
    /// }
    /// async fn me(id: u32) -> Result<u32, String> { Ok(id) }
    ///
    /// fn authed() -> Router<Option<u32>, u32> {
    ///     Router::new().then(login)
    /// }
    /// let router = authed().query("me", me);
    /// ```
    #[track_caller]
    pub fn then<L, M: 'static>(mut self, layer: L) -> Router<TCtx, L::Next>
    where
        L: Shape<M> + RouterLayer<M, Context = I> + 'static,
        I: 'static,
        TCtx: 'static,
    {
        if let Some((path, procedure)) = self.procedures.first_key_value() {
            self.errors.push(RouterBuildError::LateLayer {
                path: path.clone(),
                registered: procedure.location,
                location: *Location::caller(),
            });
        }
        // Wrap inside out so the first declared layer runs first.
        let wrap = self.wrap;
        let layer = layer.into_wrapper();
        Router {
            wrap: Box::new(move |p| wrap(layer(p))),
            setup: self.setup,
            errors: self.errors,
            policy: self.policy,
            freshness: self.freshness,
            scope_declaration: self.scope_declaration,
            procedures: self.procedures,
        }
    }

    /// Partition freshness using the context produced by the preceding middleware.
    ///
    /// Add this before registering routes, including nested groups. The extractor receives the
    /// context at this point in the middleware chain. When multiple `freshness_scope` bindings
    /// apply to a procedure (for example a root fallback plus an authenticated subgroup, or a
    /// user group refined into an organization group), the **innermost** binding wins and outer
    /// extractors do not run. Returning `None` explicitly leaves a call unscoped and unversioned.
    ///
    /// Requires [Self::freshness] on the root router. A stateful change log requires at least one
    /// explicit scope binding for every query and mutation. Stateless freshness allows zero or more.
    ///
    /// ```
    /// use rspc::{Freshness, FreshnessScope, Router};
    /// struct User(u32);
    /// async fn login(id: Option<u32>) -> Result<User, String> {
    ///     id.map(User).ok_or_else(|| "sign in first".to_owned())
    /// }
    /// let router = Router::new()
    ///     .freshness(Freshness::in_memory())
    ///     .then(login)
    ///     .freshness_scope(|user| FreshnessScope::new(format!("user:{}", user.0)).ok())
    ///     .query("me", |user: User| async move { Ok::<_, String>(user.0) });
    /// ```
    #[track_caller]
    pub fn freshness_scope(
        mut self,
        extract: impl Fn(&I) -> Option<FreshnessScope> + Send + Sync + 'static,
    ) -> Self
    where
        I: Send + 'static,
        TCtx: 'static,
    {
        self.scope_declaration = Some(Location::caller());
        let extract = Arc::new(extract);
        self.then(move || {
            let extract = Arc::clone(&extract);
            crate::middleware::Layer::freshness_scope(move |ctx| extract(ctx))
        })
    }

    // Both a procedure and a nested router reserve the whole top-level key.
    #[track_caller]
    fn check_key(&mut self, key: &str) -> bool {
        let caller = *Location::caller();
        if let Some(reason) = validate_key_segment(key) {
            self.errors.push(RouterBuildError::InvalidProcedureKey {
                path: vec![key.to_owned().into()],
                reason,
                location: caller,
            });
        } else if let Some((_, original)) = self.procedures.iter().find(|(k, _)| k[0] == key) {
            self.errors.push(RouterBuildError::DuplicateProcedureKey {
                path: vec![key.to_owned().into()],
                original: original.location,
                duplicate: caller,
            });
        } else {
            return true;
        }
        false
    }

    /// Register a named factory by identity. Pass the item itself, e.g.
    /// `router.register("get", get)`. A factory can only be mounted once per router.
    #[track_caller]
    pub fn register<F>(self, key: impl Into<Cow<'static, str>>, factory: F) -> Self
    where
        F: crate::ProcedureExt<Context = I>,
    {
        let mut procedure = factory.build_definition();
        let reference = factory.reference();
        procedure.factory = Some((reference.id, *Location::caller()));
        self.procedure(key, procedure)
    }

    #[track_caller]
    pub fn procedure(
        mut self,
        key: impl Into<Cow<'static, str>>,
        procedure: impl Into<ErasedProcedure<I>>,
    ) -> Self {
        let key = key.into();
        if self.check_key(&key) {
            let procedure = (self.wrap)(procedure.into());
            self.procedures.insert(vec![key], procedure);
        }

        self
    }
}

impl<TCtx, I, const CLOSED: bool> Router<TCtx, I, CLOSED> {
    /// Register a hook that runs during [RouterPlan::bind] or [Router::build].
    ///
    /// Every router-level setup hook (registered here, or on a router which is later nested or
    /// merged in) runs before any procedure-level setup hook (see
    /// [`crate::ProcedureBuilder::setup`]). Router-level hooks run in registration order, while
    /// procedure-level hooks run in sorted key order using the procedure's full flattened key.
    ///
    /// Setup hooks receive a mutable reference to the router's [`State`], making them the place to
    /// initialise shared resources (e.g. a database connection pool) for use in your resolvers.
    pub fn setup(mut self, func: impl FnOnce(&mut State) + 'static) -> Self {
        self.setup.push(Box::new(func));
        self
    }

    /// Configure a default unary execution timeout (`query` and `mutation`) for procedures in this
    /// router (`PROTOCOL.md` LIM-01).
    ///
    /// Precedence from lowest to highest: endpoint default << outer router default <<
    /// nested/merged router default << procedure setting. Pass `None` to explicitly disable
    /// timeouts for this router even when an outer router or endpoint sets one.
    ///
    /// # Panics
    ///
    /// Panics if `duration` is `Some(Duration::ZERO)`.
    pub fn timeout(mut self, duration: Option<Duration>) -> Self {
        if let Some(dur) = duration {
            assert!(!dur.is_zero(), "router timeout must be greater than zero");
        }
        self.policy.timeout = Some(duration);
        self
    }

    /// Configure a default maximum serialized response or SSE frame payload size in bytes for
    /// procedures in this router (`PROTOCOL.md` LIM-02).
    ///
    /// Precedence from lowest to highest: endpoint default << outer router default <<
    /// nested/merged router default << procedure setting. Pass `None` to explicitly disable the
    /// limit for this router.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is `Some(0)`.
    pub fn response_limit(mut self, bytes: Option<usize>) -> Self {
        crate::procedure::check_response_limit(bytes);
        self.policy.response_limit = Some(bytes);
        self
    }

    /// Configure whether mutations in this router continue running to completion in a supervised
    /// task after the client disconnects (`PROTOCOL.md` CANCEL-01, LIM-04).
    ///
    /// Precedence from lowest to highest: endpoint default << outer router default <<
    /// nested/merged router default << procedure setting.
    pub fn supervise_mutations(mut self, enabled: bool) -> Self {
        self.policy.supervise_mutations = Some(enabled);
        self
    }

    /// Allow queries and invalidating mutations in this router to share a response.
    /// Enable only when reads see committed writes and procedure middleware performs
    /// all authorization. Exclude writes that change credentials or their claims.
    pub fn single_flight(mut self, enabled: bool) -> Self {
        self.policy.single_flight = Some(enabled);
        self
    }

    /// Enable end-to-end cache freshness (stateless ETags + tags, optional scoped `ChangeLog`,
    /// in-router `change_feed()` replay, and optional dev-mode invalidation checking) on this router.
    ///
    /// Must be configured on the root router (before [`Self::build`] / [`Self::compile`]).
    /// Calling `.freshness(...)` on a child router that is later mounted via [`Self::nest`]
    /// or [`Self::merge`] produces [`RouterBuildError::NestedFreshness`]. Wrapping the root
    /// with [`Self::with`] preserves this configuration. When using a change log, bind
    /// each query and mutation with [Self::freshness_scope] or [crate::middleware::Layer::freshness_scope].
    #[track_caller]
    pub fn freshness(mut self, freshness: Freshness) -> Self {
        self.freshness = Some((freshness.0, *Location::caller()));
        self
    }

    /// Configure a concurrency cap shared across mutations inheriting from this router
    /// (`PROTOCOL.md` LIM-03).
    ///
    /// Precedence from lowest to highest: endpoint default << outer router default <<
    /// nested/merged router default << procedure setting. Pass `None` to explicitly disable the
    /// concurrency cap for mutations in this router.
    ///
    /// # Panics
    ///
    /// Panics if `limit` is `Some(0)`.
    pub fn max_concurrent_mutations(mut self, limit: Option<usize>) -> Self {
        self.policy.max_concurrent_mutations = crate::procedure::mutation_limit(limit);
        self
    }

    fn bake_policy(&mut self) {
        for proc in self.procedures.values_mut() {
            proc.policy = proc.policy.or_else_from(&self.policy);
        }
    }
}

impl<TCtx> Router<TCtx> {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<TCtx, I> Router<TCtx, I> {
    fn prepare_child<N, const CLOSED: bool>(
        &mut self,
        child: &mut Router<I, N, CLOSED>,
        path: &[Cow<'static, str>],
    ) {
        child.bake_policy();
        self.scope_declaration = self.scope_declaration.or(child.scope_declaration);
        if let Some((_, location)) = child.freshness.take() {
            self.errors.push(RouterBuildError::NestedFreshness {
                path: path.to_vec(),
                location,
            });
        }
    }

    /// Mount a child under a prefix, applying the parent middleware to every child route.
    #[track_caller]
    pub fn nest<N, const CLOSED: bool>(
        mut self,
        prefix: impl Into<Cow<'static, str>>,
        mut other: Router<I, N, CLOSED>,
    ) -> Self {
        let prefix = prefix.into();
        self.prepare_child(&mut other, std::slice::from_ref(&prefix));
        let nested_errors = other
            .errors
            .into_iter()
            .map(|e| e.with_prefix(prefix.clone()));

        if self.check_key(&prefix) {
            self.setup.append(&mut other.setup);
            self.procedures
                .extend(other.procedures.into_iter().map(|(mut key, v)| {
                    key.insert(0, prefix.clone());
                    (key, (self.wrap)(v))
                }));
        }
        self.errors.extend(nested_errors);
        self
    }

    /// Mount a child at this level, applying the parent middleware to every child route.
    #[track_caller]
    pub fn merge<N, const CLOSED: bool>(mut self, mut other: Router<I, N, CLOSED>) -> Self {
        self.prepare_child(&mut other, &[]);

        for (k, original) in other.procedures.iter() {
            if let Some(new) = self.procedures.get(k) {
                self.errors.push(RouterBuildError::DuplicateProcedureKey {
                    path: k.clone(),
                    original: original.location,
                    duplicate: new.location,
                });
            } else if let Some((existing_key, existing)) =
                self.procedures.iter().find(|(ek, _)| paths_overlap(ek, k))
            {
                let conflict_path = if existing_key.len() <= k.len() {
                    existing_key.clone()
                } else {
                    k.clone()
                };
                self.errors.push(RouterBuildError::DuplicateProcedureKey {
                    path: conflict_path,
                    original: existing.location,
                    duplicate: original.location,
                });
            }
        }

        self.setup.append(&mut other.setup);
        self.procedures.extend(
            other
                .procedures
                .into_iter()
                .map(|(key, p)| (key, (self.wrap)(p))),
        );
        self.errors.extend(other.errors);

        self
    }
}

impl<TCtx, I, const CLOSED: bool> Router<TCtx, I, CLOSED> {
    /// Wrap the entire group with an outer layer and close it to registration.
    /// Accepts the same middleware as [Router::then]. Each call adds a layer
    /// outside the previous ones, so the last layer runs first.
    /// Attach the result to a parent with `nest` or `merge`.
    ///
    /// Even a same-context layer must cover the whole group.
    /// ```compile_fail,E0599
    /// use rspc::{middleware::Layer, Procedure, Router};
    /// let _ = Router::<()>::new()
    ///     .with(|| Layer::<()>::map(|ctx, _| async move { Ok(ctx) }))
    ///     .procedure("late", Procedure::builder::<String>().query(|_: (), _: ()| async { Ok(1) }));
    /// ```
    pub fn with<L, M>(self, layer: L) -> LayeredRouter<L::Context>
    where
        L: Shape<M> + RouterLayer<M, Next = TCtx>,
    {
        let layer = layer.into_wrapper();
        Router {
            wrap: Box::new(|p| p),
            setup: self.setup,
            errors: self.errors,
            policy: self.policy,
            freshness: self.freshness,
            scope_declaration: self.scope_declaration,
            procedures: self
                .procedures
                .into_iter()
                .map(|(key, p)| (key, layer(p)))
                .collect(),
        }
    }

    /// Compile the router and bind it with an empty [State].
    pub fn build(self) -> Result<(Procedures<TCtx>, Types), Vec<RouterBuildError>>
    where
        TCtx: 'static,
    {
        Ok(self.compile()?.bind())
    }

    /// Validate routes and collect their types without running setup hooks.
    ///
    /// Tooling can inspect or export [RouterPlan::contract] and drop the plan.
    /// Keep service initialization in setup hooks or supply services at bind time.
    /// Registration still calls procedure and layer factories.
    ///
    /// ```
    /// use rspc::Router;
    ///
    /// async fn ping(_: ()) -> Result<String, String> { Ok("pong".into()) }
    /// let plan = Router::new().query("ping", ping).compile().unwrap();
    /// assert_eq!(plan.contract().procedures()[0].key, "ping");
    /// # #[cfg(feature = "typescript")]
    /// let bindings = rspc::Typescript::default().export(plan.contract()).unwrap();
    /// let (procedures, types) = plan.bind();
    /// ```
    pub fn compile(mut self) -> Result<RouterPlan<TCtx>, Vec<RouterBuildError>> {
        if !self.errors.is_empty() {
            return Err(self.errors);
        }

        let freshness_runtime = self.freshness.take().map(|(runtime, _)| runtime);
        let stateful = freshness_runtime
            .as_ref()
            .is_some_and(|rt| rt.changelog.is_some());
        let mut scope_declaration = self.scope_declaration.copied();

        // Detect distinct key paths that flatten to the same wire key (for example
        // `.procedure("users.get", ..)` and `.nest("users", ..procedure("get", ..))`).
        let mut seen_flat: HashMap<Cow<'static, str>, Location<'static>> = HashMap::new();
        let mut targets = Targets::new();
        for (key, proc) in &self.procedures {
            let full_key = get_flattened_name(key);
            let scopes = proc.layers.scope_layers;
            if scopes > 0 {
                scope_declaration.get_or_insert(proc.location);
            }
            let invalid = |reason| RouterBuildError::InvalidMiddleware {
                path: key.clone(),
                reason,
                location: proc.location,
            };
            if proc.invalid_layer_order {
                self.errors.push(invalid(
                    "context layers must run before input transforms and validators",
                ));
            } else if proc.freshness.is_change_feed && !stateful {
                self.errors.push(RouterBuildError::MissingChangeLog {
                    path: key.clone(),
                    location: proc.location,
                });
            } else if stateful
                && scopes == 0
                && (proc.kind != ProcedureKind::Subscription || proc.freshness.is_change_feed)
            {
                self.errors.push(RouterBuildError::MissingFreshnessScope {
                    path: key.clone(),
                    location: proc.location,
                });
            }
            if let Some((id, location)) = proc.factory {
                let target = crate::reference::Target {
                    location,
                    key: full_key.clone(),
                };
                if let Some(previous) = targets.insert(id, target) {
                    self.errors.push(RouterBuildError::DuplicateFactory {
                        path: key.clone(),
                        other: previous.key.into_owned(),
                        original: previous.location,
                        duplicate: location,
                    });
                }
            }
            if let Some(&original) = seen_flat.get(&full_key) {
                self.errors.push(RouterBuildError::DuplicateProcedureKey {
                    path: key.clone(),
                    original,
                    duplicate: proc.location,
                });
            } else {
                seen_flat.insert(full_key, proc.location);
            }
        }

        if freshness_runtime.is_none()
            && let Some(location) = scope_declaration
        {
            self.errors
                .push(RouterBuildError::MissingFreshness { location });
        }
        validate_router_context_headers(&self.procedures, &mut self.errors);

        if !self.errors.is_empty() {
            return Err(self.errors);
        }

        self.bake_policy();
        let max_tags = freshness_runtime
            .as_ref()
            .map_or(DEFAULT_MAX_TAGS, |r| r.max_tags);

        let mut types = SpectaTypes::default();
        let mut procedure_types = BTreeMap::new();
        let mut procedures = Vec::with_capacity(self.procedures.len());
        let mut router_freshness_enabled = freshness_runtime.is_some();
        for (mut key, mut p) in self.procedures {
            let full_key = get_flattened_name(&key);
            let canonical_path: Vec<String> = key.iter().map(ToString::to_string).collect();
            let freshness_enabled = p.kind != ProcedureKind::Subscription
                && (freshness_runtime.is_some() || p.freshness.is_configured());
            router_freshness_enabled |= freshness_enabled;
            let effective_invalidates = p.freshness.has_writes();
            let mut policy = p.policy;
            if !(p.kind == ProcedureKind::Query
                || (p.kind == ProcedureKind::Mutation
                    && (effective_invalidates || freshness_runtime.is_some())))
            {
                policy.single_flight = None;
            }
            let middleware_errors = p
                .layers
                .errors
                .into_iter()
                .filter_map(|f| f(&mut types))
                .collect();
            let (input, output, error) = (p.signature)(&mut types);
            if let Some(conflict_loc) = p.freshness.pagination_conflict {
                let first_loc = p
                    .freshness
                    .cursor
                    .as_ref()
                    .map(|(_, loc)| *loc)
                    .or(p.freshness.next_page_location)
                    .unwrap_or(p.location);
                self.errors.push(RouterBuildError::ConflictingPagination {
                    path: key.clone(),
                    original: first_loc,
                    duplicate: conflict_loc,
                });
                continue;
            }
            let resolved_cursor = match p.freshness.cursor.take() {
                Some((pending, loc)) => {
                    match crate::cursor::resolve_cursor(&pending, &input, &output, &types) {
                        Ok(resolved) => {
                            p.freshness.cursor_stepper =
                                Some(crate::cursor::build_json_cursor_stepper(&resolved));
                            Some(resolved)
                        }
                        Err(reason) => {
                            self.errors.push(RouterBuildError::InvalidCursor {
                                path: key.clone(),
                                reason,
                                location: loc,
                            });
                            continue;
                        }
                    }
                }
                None => None,
            };
            let wire_reads =
                normalize_and_collapse_tags(p.freshness.static_reads.clone(), max_tags);
            let paginated = p.freshness.cursor_stepper.is_some();
            let max_age_ms = p
                .freshness
                .max_age
                .map(|d| d.as_millis().min(u64::MAX as u128) as u64);

            let ty = ProcedureType {
                single_flight: policy.single_flight == Some(true),
                freshness_enabled,
                invalidates: effective_invalidates,
                resumable: p.resumable,
                freshness_reads: wire_reads.clone(),
                paginated,
                cursor: resolved_cursor,
                max_age_ms,
                kind: p.kind,
                location: p.location,
                input,
                output,
                error,
                context_headers: p.layers.headers.iter().map(|c| c.spec.clone()).collect(),
                middleware_errors,
            };

            let mut current = &mut procedure_types;
            let name = key.pop().expect("every procedure has a name");
            for part in key {
                let node = current
                    .entry(part)
                    .or_insert_with(|| TypesOrType::Types(Default::default()));
                let TypesOrType::Types(children) = node else {
                    unreachable!("validated paths cannot overlap");
                };
                current = children;
            }
            current.insert(name, TypesOrType::Type(ty));

            let proc_freshness = ProcedureFreshness {
                runtime: freshness_runtime.clone().filter(|_| freshness_enabled),
                static_reads: Arc::from(wire_reads),
                cursor_stepper: p.freshness.cursor_stepper,
                max_age: p.freshness.max_age,
                unversioned: p.freshness.unversioned,
                enabled: freshness_enabled,
            };

            procedures.push(PlannedProcedure {
                key: full_key,
                canonical_path,
                kind: p.kind,
                resumable: p.resumable,
                policy,
                setup: p.layers.setup,
                context_headers: p.layers.headers,
                bound_freshness: if freshness_enabled {
                    Some(BoundFreshness {
                        runtime: proc_freshness.runtime.clone(),
                        static_reads: p.freshness.static_reads,
                        static_writes: p.freshness.static_writes,
                        static_evicts: p.freshness.static_evicts,
                        max_age: proc_freshness.max_age,
                        unversioned: proc_freshness.unversioned,
                    })
                } else if p.freshness.is_change_feed {
                    Some(BoundFreshness {
                        runtime: freshness_runtime.clone(),
                        static_reads: Vec::new(),
                        static_writes: Vec::new(),
                        static_evicts: Vec::new(),
                        max_age: None,
                        unversioned: false,
                    })
                } else {
                    None
                },
                proc_freshness,
                bind: p.bind,
            });
        }

        if !self.errors.is_empty() {
            return Err(self.errors);
        }

        Ok(RouterPlan {
            types: Types {
                types,
                procedures: procedure_types,
                freshness_enabled: router_freshness_enabled,
            },
            targets,
            setup: self.setup,
            freshness_runtime,
            procedures,
        })
    }
}

/// A validated router with a ready-to-export contract and deferred setup hooks.
#[must_use]
pub struct RouterPlan<TCtx = ()> {
    types: Types,
    targets: Targets,
    setup: Vec<RouterSetup>,
    freshness_runtime: Option<FreshnessRuntime>,
    // Keep the original BTreeMap's path order for procedure setup.
    procedures: Vec<PlannedProcedure<TCtx>>,
}

struct PlannedProcedure<TCtx> {
    key: Cow<'static, str>,
    canonical_path: Vec<String>,
    kind: ProcedureKind,
    resumable: bool,
    policy: ProcedurePolicy,
    setup: Vec<SetupHook>,
    context_headers: Vec<RegisteredContextHeader>,
    bound_freshness: Option<BoundFreshness>,
    proc_freshness: ProcedureFreshness,
    bind: BindHandler<TCtx>,
}

impl<TCtx> fmt::Debug for RouterPlan<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterPlan")
            .field("procedure_count", &self.procedures.len())
            .finish_non_exhaustive()
    }
}

impl<TCtx> RouterPlan<TCtx> {
    /// Borrow the compiled metadata for introspection or binding generation.
    pub fn contract(&self) -> &Types {
        &self.types
    }

    /// Inspect each procedure's full key and resolved router policy before binding.
    /// Unset values still inherit from the endpoint.
    pub fn policies(&self) -> impl Iterator<Item = (&str, &ProcedurePolicy)> {
        self.procedures.iter().map(|p| (p.key.as_ref(), &p.policy))
    }

    /// Consume the plan, run setup once and return the runnable procedures and original contract.
    ///
    /// Use [Self::bind_with_state] if an extension needs values before setup begins.
    pub fn bind(self) -> (Procedures<TCtx>, Types)
    where
        TCtx: 'static,
    {
        self.bind_with_state(State::default())
    }

    /// Like [Self::bind], with initial router-wide [State] available to all setup
    /// hooks in the order documented by [Router::setup]. The transport supplies
    /// the request context separately.
    pub fn bind_with_state(mut self, mut state: State) -> (Procedures<TCtx>, Types)
    where
        TCtx: 'static,
    {
        if !self.targets.is_empty() {
            state.insert(self.targets);
        }
        for setup in self.setup {
            setup(&mut state);
        }
        for p in &mut self.procedures {
            for setup in p.setup.drain(..) {
                let meta = ProcedureMeta::new(p.key.clone(), p.kind, Arc::default());
                setup(&mut state, meta);
            }
        }

        let state = Arc::new(state);
        let procedures = self
            .procedures
            .into_iter()
            .map(|p| {
                let meta = ProcedureMeta::new(p.key.clone(), p.kind, state.clone());
                let handler = (p.bind)(meta, p.bound_freshness);
                let procedure = rspc_procedure::Procedure::new_with_context_headers(
                    p.kind,
                    p.context_headers,
                    move |ctx, input, parsed| {
                        handler(crate::middleware::Root::Direct(ctx), input, parsed)
                    },
                )
                .with_resumable(p.resumable)
                .with_canonical_path(p.canonical_path)
                .with_freshness(p.proc_freshness)
                .with_policy(p.policy);
                (p.key, procedure)
            })
            .collect();

        let built = Procedures::new(procedures, state).with_freshness(self.freshness_runtime);
        (built, self.types)
    }
}

impl<TCtx, I, const CLOSED: bool> fmt::Debug for Router<TCtx, I, CLOSED> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let procedure_keys = |kind: ProcedureKind| {
            self.procedures
                .iter()
                .filter(move |(_, p)| p.kind == kind)
                .map(|(k, _)| k.join("."))
                .collect::<Vec<_>>()
        };

        f.debug_struct("Router")
            .field("queries", &procedure_keys(ProcedureKind::Query))
            .field("mutations", &procedure_keys(ProcedureKind::Mutation))
            .field(
                "subscriptions",
                &procedure_keys(ProcedureKind::Subscription),
            )
            .finish()
    }
}

impl<'a, TCtx, I, const CLOSED: bool> IntoIterator for &'a Router<TCtx, I, CLOSED> {
    type Item = (&'a Vec<Cow<'static, str>>, &'a ErasedProcedure<TCtx>);
    type IntoIter =
        std::collections::btree_map::Iter<'a, Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>;

    fn into_iter(self) -> Self::IntoIter {
        self.procedures.iter()
    }
}

fn get_flattened_name(name: &[Cow<'static, str>]) -> Cow<'static, str> {
    if name.len() == 1 {
        // By cloning we are ensuring we passthrough to the `Cow` to avoid cloning if this is a `&'static str`.
        // Doing `.join` will always produce a new `String` removing the `&'static str` optimization.
        name[0].clone()
    } else {
        name.join(".").into()
    }
}

const RESERVED_JS_SEGMENTS: &[&str] = &[
    "then",
    "toJSON",
    "toString",
    "valueOf",
    "__proto__",
    "constructor",
    "prototype",
];

fn validate_key_segment(segment: &str) -> Option<&'static str> {
    if segment.is_empty() {
        return Some("procedure key segment must not be empty");
    }
    if segment.contains('/') {
        return Some("procedure key must not contain '/' (PROTOCOL.md HTTP-01)");
    }
    if segment.split('.').any(str::is_empty) {
        return Some("procedure key must not contain empty dot-separated segments");
    }
    if segment
        .split('.')
        .any(|sub| RESERVED_JS_SEGMENTS.contains(&sub))
    {
        return Some(
            "procedure key segment conflicts with a reserved JavaScript proxy or Object property",
        );
    }
    None
}

fn paths_overlap(a: &[Cow<'static, str>], b: &[Cow<'static, str>]) -> bool {
    let min_len = a.len().min(b.len());
    min_len > 0 && a[..min_len] == b[..min_len]
}

fn validate_router_context_headers<TCtx>(
    procedures: &BTreeMap<Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>,
    errors: &mut Vec<RouterBuildError>,
) {
    let mut key_to_header = HashMap::new();
    let mut header_to_key = HashMap::new();

    for (path, proc) in procedures {
        let mut invalid = |reason| {
            errors.push(RouterBuildError::InvalidContextHeader {
                path: path.clone(),
                reason,
                location: proc.location,
            })
        };
        let mut seen_in_chain = HashSet::new();
        for ctx in &proc.layers.headers {
            let (key, header) = (ctx.spec.key, ctx.spec.header);
            if !is_valid_context_key(key) {
                invalid(format!(
                    "context header key '{key}' must be a valid non-reserved TypeScript identifier"
                ));
            }
            if !is_valid_header_name(header) {
                invalid(format!(
                    "context header '{header}' must be a lowercase HTTP field name"
                ));
            } else if is_reserved_header_name(header) {
                invalid(format!(
                    "context header '{header}' is reserved or forbidden by Fetch"
                ));
            }
            if !seen_in_chain.insert(key) {
                invalid(format!(
                    "context header key '{key}' is taken more than once in the same procedure chain"
                ));
            }
            let prior_header = *key_to_header.entry(key).or_insert(header);
            if prior_header != header {
                invalid(format!(
                    "context header key '{key}' is bound to conflicting headers '{prior_header}' and '{header}'"
                ));
            }
            let prior_key = *header_to_key.entry(header).or_insert(key);
            if prior_key != key {
                invalid(format!(
                    "context header '{header}' is bound to conflicting keys '{prior_key}' and '{key}'"
                ));
            }
        }
    }
}

/// A configuration error detected by [`Router::compile`] or [`Router::build`].
#[derive(Clone, PartialEq, Eq)]
pub enum RouterBuildError {
    /// [Router::then] would leave an existing procedure without the new middleware.
    LateLayer {
        path: Vec<Cow<'static, str>>,
        registered: Location<'static>,
        location: Location<'static>,
    },
    /// A middleware chain cannot safely establish its input or scope boundary.
    InvalidMiddleware {
        path: Vec<Cow<'static, str>>,
        reason: &'static str,
        location: Location<'static>,
    },
    /// A named procedure must have exactly one path in a built router.
    DuplicateFactory {
        path: Vec<Cow<'static, str>>,
        other: String,
        original: Location<'static>,
        duplicate: Location<'static>,
    },
    /// Two procedures or nested routers conflict at the same path or flattened key.
    DuplicateProcedureKey {
        path: Vec<Cow<'static, str>>,
        original: Location<'static>,
        duplicate: Location<'static>,
    },
    /// A procedure key or nest prefix is empty, contains `/`, has empty dot segments, or uses a
    /// reserved JavaScript proxy / Object property name.
    InvalidProcedureKey {
        path: Vec<Cow<'static, str>>,
        reason: &'static str,
        location: Location<'static>,
    },
    /// A [`crate::ContextHeader`] declaration violated `PROTOCOL.md` CTX-01.
    InvalidContextHeader {
        path: Vec<Cow<'static, str>>,
        reason: String,
        location: Location<'static>,
    },
    /// A scope binding requires a freshness configuration on the root router.
    MissingFreshness { location: Location<'static> },
    /// A `change_feed()` procedure requires a stateful [`crate::Freshness`] change log on the root router.
    MissingChangeLog {
        path: Vec<Cow<'static, str>>,
        location: Location<'static>,
    },
    /// A change log requires one explicit scope binding for every query, mutation, and change feed.
    MissingFreshnessScope {
        path: Vec<Cow<'static, str>>,
        location: Location<'static>,
    },
    /// [`Router::freshness`] was configured on a nested or merged child router.
    NestedFreshness {
        path: Vec<Cow<'static, str>>,
        location: Location<'static>,
    },
    /// A declarative `.paginated(...)` cursor failed directional Serde shape validation.
    InvalidCursor {
        path: Vec<Cow<'static, str>>,
        reason: String,
        location: Location<'static>,
    },
    /// A query declared pagination more than once (e.g. combining `.paginated(...)` and `.next_page(...)`).
    ConflictingPagination {
        path: Vec<Cow<'static, str>>,
        original: Location<'static>,
        duplicate: Location<'static>,
    },
}

impl RouterBuildError {
    fn with_prefix(mut self, prefix: Cow<'static, str>) -> Self {
        let path = match &mut self {
            Self::MissingFreshness { .. } => return self,
            Self::LateLayer { path, .. }
            | Self::InvalidMiddleware { path, .. }
            | Self::DuplicateFactory { path, .. }
            | Self::DuplicateProcedureKey { path, .. }
            | Self::InvalidProcedureKey { path, .. }
            | Self::InvalidContextHeader { path, .. }
            | Self::MissingChangeLog { path, .. }
            | Self::MissingFreshnessScope { path, .. }
            | Self::NestedFreshness { path, .. }
            | Self::InvalidCursor { path, .. }
            | Self::ConflictingPagination { path, .. } => path,
        };
        path.insert(0, prefix);
        self
    }
}

impl fmt::Debug for RouterBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LateLayer {
                path,
                registered,
                location,
            } => write!(
                f,
                "Router::then at {location} would skip '{}' (registered at {registered}). Call .then(...) before registering procedures or wrap the group with .with(...).",
                path.join(".")
            ),
            Self::InvalidMiddleware {
                path,
                reason,
                location,
            } => write!(
                f,
                "Invalid middleware on '{}' at {location}: {reason}",
                path.join(".")
            ),
            Self::DuplicateFactory {
                path,
                other,
                original,
                duplicate,
            } => write!(
                f,
                "Procedure mounted at both '{other}' ({original}) and '{}' ({duplicate}). Use a distinct function for each alias.",
                path.join(".")
            ),
            Self::DuplicateProcedureKey {
                path,
                original,
                duplicate,
            } => writeln!(
                f,
                "Duplicate procedure at path {path:?}. Original: {original} Duplicate: {duplicate}"
            ),
            Self::InvalidProcedureKey {
                path,
                reason,
                location,
            } => writeln!(
                f,
                "Invalid procedure key at path {path:?}: {reason}. Location: {location}"
            ),
            Self::InvalidContextHeader {
                path,
                reason,
                location,
            } => writeln!(
                f,
                "Invalid context header at path {path:?}: {reason}. Location: {location}"
            ),
            Self::MissingFreshness { location } => write!(
                f,
                "The freshness_scope binding at {location} requires .freshness(...) on the root router. Use Freshness::stateless() for partitioned metadata without a change log."
            ),
            Self::MissingChangeLog { path, location } => write!(
                f,
                "Change feed '{}' at {location} requires a stateful .freshness(Freshness::in_memory()) or .freshness(Freshness::with_changelog(...)) on the root router.",
                path.join(".")
            ),
            Self::MissingFreshnessScope { path, location } => write!(
                f,
                r#"Procedure '{}' at {location} needs a freshness scope because the router has a change log. Use .freshness_scope(|ctx| ...) for tenant partitioning, .freshness_scope(|_| Some(FreshnessScope::shared())) for a shared partition, or .freshness_scope(|_| None) for unversioned calls."#,
                path.join(".")
            ),
            Self::NestedFreshness { path, location } => writeln!(
                f,
                "Router::freshness at {location} (path {path:?}) must be configured on the root router. Move it out of the nested or merged child router."
            ),
            Self::InvalidCursor {
                path,
                reason,
                location,
            } => writeln!(
                f,
                "Invalid pagination cursor on '{}' at {location}: {reason}",
                path.join(".")
            ),
            Self::ConflictingPagination {
                path,
                original,
                duplicate,
            } => writeln!(
                f,
                "Conflicting pagination declarations on '{}' (first at {original}, duplicate at {duplicate}). Use either .paginated(...) or .next_page(...), not both.",
                path.join(".")
            ),
        }
    }
}

impl fmt::Display for RouterBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for RouterBuildError {}
