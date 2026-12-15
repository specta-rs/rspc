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
    is_reserved_header_name, is_valid_context_key, is_valid_header_name, ConcurrencyLimit,
    ConcurrencyLimiter, ProcedurePolicy, Procedures,
};

use crate::{procedure::ErasedProcedure, types::TypesOrType, ProcedureKind, State, Types};

#[derive(Clone, Copy, Debug, Default)]
struct RouterPolicy {
    timeout: Option<Option<Duration>>,
    response_limit: Option<Option<usize>>,
    single_flight: Option<bool>,
    supervise_mutations: Option<bool>,
    max_concurrent_mutations: Option<Option<usize>>,
}

impl RouterPolicy {
    fn into_procedure_policy(self) -> ProcedurePolicy {
        let max_concurrent_mutations = match self.max_concurrent_mutations {
            None => ConcurrencyLimit::Inherit,
            Some(None) => ConcurrencyLimit::Unlimited,
            Some(Some(cap)) => ConcurrencyLimit::Limited(Arc::new(ConcurrencyLimiter::new(cap))),
        };
        ProcedurePolicy {
            timeout: self.timeout,
            response_limit: self.response_limit,
            single_flight: self.single_flight,
            supervise_mutations: self.supervise_mutations,
            max_concurrent_mutations,
        }
    }
}

/// A group of procedures. [Self::with] closes the group to further registration.
pub struct Router<TCtx = (), const LAYERED: bool = false> {
    setup: Vec<Box<dyn FnOnce(&mut State) + 'static>>,
    types: SpectaTypes,
    procedures: BTreeMap<Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>,
    errors: Vec<RouterBuildError>,
    policy: RouterPolicy,
}

/// A router with at least one group layer. Mount it on a parent to add siblings.
pub type LayeredRouter<C = ()> = Router<C, true>;

impl<TCtx> Default for Router<TCtx> {
    fn default() -> Self {
        Self {
            setup: Default::default(),
            types: Default::default(),
            procedures: Default::default(),
            errors: vec![],
            policy: RouterPolicy::default(),
        }
    }
}

impl<TCtx> Router<TCtx> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a named factory by identity. Pass the item itself, e.g.
    /// `router.register("get", get)`. A factory can only be mounted once per router.
    #[track_caller]
    pub fn register<F>(self, key: impl Into<Cow<'static, str>>, factory: F) -> Self
    where
        F: crate::ProcedureExt,
        F::Procedure: crate::Definition<Context = TCtx> + Into<ErasedProcedure<TCtx>>,
    {
        let mut procedure = factory.build_definition().into();
        let reference = factory.reference();
        procedure.factory = Some((reference.id, *Location::caller()));
        self.procedure(key, procedure)
    }

    #[track_caller]
    pub fn procedure(
        mut self,
        key: impl Into<Cow<'static, str>>,
        procedure: impl Into<ErasedProcedure<TCtx>>,
    ) -> Self {
        let key = key.into();
        let caller = *Location::caller();

        if let Some(reason) = validate_key_segment(&key) {
            self.errors.push(RouterBuildError::InvalidProcedureKey {
                path: vec![key],
                reason,
                location: caller,
            });
            return self;
        }

        if let Some((_, original)) = self.procedures.iter().find(|(k, _)| k[0] == key) {
            self.errors.push(RouterBuildError::DuplicateProcedureKey {
                path: vec![key],
                original: original.location,
                duplicate: caller,
            });
        } else {
            let procedure = procedure.into();
            self.procedures.insert(vec![key], procedure);
        }

        self
    }
}

impl<TCtx, const L: bool> Router<TCtx, L> {
    /// Registers a hook which is run when the router is built.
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
        if let Some(limit) = bytes {
            assert!(limit > 0, "response_limit must be greater than zero");
        }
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
        if let Some(cap) = limit {
            assert!(
                cap > 0,
                "max_concurrent_mutations must be greater than zero"
            );
        }
        self.policy.max_concurrent_mutations = Some(limit);
        self
    }

    fn bake_policy(&mut self) {
        let policy = self.policy.into_procedure_policy();
        for proc in self.procedures.values_mut() {
            proc.policy = proc.policy.or_else_from(&policy);
        }
    }
}

impl<TCtx> Router<TCtx> {
    #[track_caller]
    pub fn nest<const L: bool>(
        mut self,
        prefix: impl Into<Cow<'static, str>>,
        mut other: Router<TCtx, L>,
    ) -> Self {
        let prefix = prefix.into();
        let caller = *Location::caller();
        other.bake_policy();
        let nested_errors = other
            .errors
            .into_iter()
            .map(|e| e.with_prefix(prefix.clone()));

        if let Some(reason) = validate_key_segment(&prefix) {
            self.errors.push(RouterBuildError::InvalidProcedureKey {
                path: vec![prefix.clone()],
                reason,
                location: caller,
            });
            self.errors.extend(nested_errors);
            return self;
        }

        if let Some((_, original)) = self.procedures.iter().find(|(k, _)| k[0] == prefix) {
            self.errors.push(RouterBuildError::DuplicateProcedureKey {
                path: vec![prefix],
                original: original.location,
                duplicate: caller,
            });
        } else {
            self.setup.append(&mut other.setup);
            self.errors.extend(nested_errors);
            self.types.extend(&other.types);
            self.procedures
                .extend(other.procedures.into_iter().map(|(mut key, v)| {
                    key.insert(0, prefix.clone());
                    (key, v)
                }));
        }

        self
    }

    #[track_caller]
    pub fn merge<const L: bool>(mut self, mut other: Router<TCtx, L>) -> Self {
        other.bake_policy();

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
        self.procedures.extend(other.procedures);
        self.types.extend(&other.types);
        self.errors.extend(other.errors);

        self
    }
}

impl<TCtx, const L: bool> Router<TCtx, L> {
    /// Wrap the entire group. The factory supplies one
    /// layer per procedure, including its setup hooks and type information.
    /// Attach the result to a parent with `nest` or `merge`.
    ///
    /// Even a same-context layer must cover the whole group.
    /// ```compile_fail,E0599
    /// use rspc::{middleware::Layer, Procedure, Router};
    /// let _ = Router::<()>::new()
    ///     .with(|| Layer::<()>::map(|ctx, _| async move { Ok(ctx) }))
    ///     .procedure("late", Procedure::builder::<String>().query(|_: (), _: ()| async { Ok(1) }));
    /// ```
    pub fn with<B, H, E>(
        self,
        layer: impl Fn() -> crate::middleware::Layer<B, TCtx, H, E>,
    ) -> LayeredRouter<B>
    where
        TCtx: Send + 'static,
        B: Send + 'static,
        H: crate::context_header::FromContextHeader,
        E: crate::Error + Send,
    {
        Router {
            setup: self.setup,
            types: self.types,
            errors: self.errors,
            policy: self.policy,
            procedures: self
                .procedures
                .into_iter()
                .map(|(key, p)| (key, p.wrap(layer())))
                .collect(),
        }
    }

    pub fn build(mut self) -> Result<(Procedures<TCtx>, Types), Vec<RouterBuildError>>
    where
        TCtx: 'static,
    {
        let mut state = State::default();
        if !self.errors.is_empty() {
            return Err(self.errors);
        }

        // Detect distinct key paths that flatten to the same wire key (for example
        // `.procedure("users.get", ..)` and `.nest("users", ..procedure("get", ..))`).
        let mut seen_flat: HashMap<Cow<'static, str>, Location<'static>> = HashMap::new();
        let mut targets = crate::reference::Targets::new();
        for (key, proc) in &self.procedures {
            let full_key = get_flattened_name(key);
            if let Some((id, location)) = proc.factory {
                let target = crate::reference::Target {
                    location,
                    key: full_key.clone(),
                    path: key.iter().map(ToString::to_string).collect(),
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

        for (path, procedure) in &self.procedures {
            for &(id, target, location) in &procedure.families {
                if !targets.contains_key(&id) {
                    self.errors
                        .push(RouterBuildError::UnregisteredInvalidationTarget {
                            path: path.clone(),
                            target,
                            location,
                        });
                }
            }
        }

        validate_router_context_headers(&self.procedures, &mut self.errors);

        if !self.errors.is_empty() {
            return Err(self.errors);
        }

        if !targets.is_empty() {
            state.insert(targets);
        }
        self.bake_policy();

        for setup in self.setup {
            setup(&mut state);
        }

        // Run procedure-level setup hooks now that final nested keys are known.
        for (key, p) in self
            .procedures
            .iter_mut()
            .filter(|(_, p)| !p.setup.is_empty())
        {
            let full_key = get_flattened_name(key);
            for setup in p.setup.drain(..) {
                let meta = crate::ProcedureMeta::new(full_key.clone(), p.kind, Arc::default());
                setup(&mut state, meta);
            }
        }
        let state = Arc::new(state);

        let mut procedure_types = BTreeMap::new();
        let procedures = self
            .procedures
            .into_iter()
            .map(|(mut key, p)| {
                let full_key = get_flattened_name(&key);
                let mut policy = p.policy;
                if !(p.kind == ProcedureKind::Query
                    || (p.kind == ProcedureKind::Mutation && p.invalidates))
                {
                    policy.single_flight = None;
                }
                let (handler, mut ty) = (p.inner)(
                    full_key.clone(),
                    state.clone(),
                    &mut self.types,
                    p.invalidates.then(|| {
                        p.families
                            .into_iter()
                            .map(|(id, _, _)| {
                                let targets = state
                                    .get::<crate::reference::Targets>()
                                    .expect("validated query targets");
                                rspc_procedure::Invalidation {
                                    path: targets[&id].path.clone(),
                                    input: None,
                                }
                            })
                            .collect()
                    }),
                    &p.context_headers,
                );
                ty.single_flight = policy.single_flight == Some(true);
                let procedure = rspc_procedure::Procedure::new_with_context_headers(
                    p.kind,
                    p.context_headers,
                    move |ctx, input, parsed| {
                        handler(crate::middleware::Root::Direct(ctx), input, parsed)
                    },
                )
                .with_policy(policy);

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

                (full_key, procedure)
            })
            .collect::<HashMap<_, _>>();

        Ok((
            Procedures::new(procedures, state),
            Types {
                types: self.types,
                procedures: procedure_types,
            },
        ))
    }
}

impl<TCtx, const L: bool> fmt::Debug for Router<TCtx, L> {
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

impl<'a, TCtx, const L: bool> IntoIterator for &'a Router<TCtx, L> {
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
        for ctx in &proc.context_headers {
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

/// Error returned by [`Router::build`] when procedure keys or context header declarations are invalid.
#[derive(Clone, PartialEq, Eq)]
pub enum RouterBuildError {
    /// A mutation declares a query that was never registered in this router.
    UnregisteredInvalidationTarget {
        path: Vec<Cow<'static, str>>,
        target: &'static str,
        location: Location<'static>,
    },
    /// A named factory must have exactly one path in a built router.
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
}

impl RouterBuildError {
    fn with_prefix(mut self, prefix: Cow<'static, str>) -> Self {
        let path = match &mut self {
            Self::UnregisteredInvalidationTarget { path, .. }
            | Self::DuplicateFactory { path, .. }
            | Self::DuplicateProcedureKey { path, .. }
            | Self::InvalidProcedureKey { path, .. }
            | Self::InvalidContextHeader { path, .. } => path,
        };
        path.insert(0, prefix);
        self
    }
}

impl fmt::Debug for RouterBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnregisteredInvalidationTarget { path, target, location } => write!(
                f, "Mutation '{}' invalidates unregistered query {target} at {location}. Mount the query with Router::register.", path.join(".")
            ),
            Self::DuplicateFactory {
                path,
                other,
                original,
                duplicate,
            } => write!(
                f,
                "Procedure factory mounted at both '{other}' ({original}) and '{}' ({duplicate}). Use a separate named factory for each alias.",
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
        }
    }
}

impl fmt::Display for RouterBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for RouterBuildError {}
