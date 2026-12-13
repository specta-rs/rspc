use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fmt,
    panic::Location,
    sync::Arc,
    time::Duration,
};

use specta::Types as SpectaTypes;

use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, ProcedurePolicy, Procedures};

use crate::{procedure::ErasedProcedure, types::TypesOrType, ProcedureKind, State, Types};

#[derive(Clone, Copy, Debug, Default)]
struct RouterPolicy {
    timeout: Option<Option<Duration>>,
    response_limit: Option<Option<usize>>,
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
            supervise_mutations: self.supervise_mutations,
            max_concurrent_mutations,
        }
    }
}

/// TODO: Examples exporting types and with `rspc_axum`
pub struct Router<TCtx = ()> {
    setup: Vec<Box<dyn FnOnce(&mut State) + 'static>>,
    types: SpectaTypes,
    procedures: BTreeMap<Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>,
    errors: Vec<DuplicateProcedureKeyError>,
    policy: RouterPolicy,
}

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

    #[track_caller]
    pub fn procedure(
        mut self,
        key: impl Into<Cow<'static, str>>,
        procedure: impl Into<ErasedProcedure<TCtx>>,
    ) -> Self {
        let key = key.into();

        if let Some((_, original)) = self.procedures.iter().find(|(k, _)| k[0] == key) {
            self.errors.push(DuplicateProcedureKeyError {
                path: vec![key],
                original: original.location,
                duplicate: Location::caller().clone(),
            });
        } else {
            let procedure = procedure.into();
            self.procedures.insert(vec![key], procedure);
        }

        self
    }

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

    #[track_caller]
    pub fn nest(mut self, prefix: impl Into<Cow<'static, str>>, mut other: Self) -> Self {
        let prefix = prefix.into();
        other.bake_policy();

        if let Some((_, original)) = self.procedures.iter().find(|(k, _)| k[0] == prefix) {
            self.errors.push(DuplicateProcedureKeyError {
                path: vec![prefix],
                original: original.location,
                duplicate: Location::caller().clone(),
            });
        } else {
            self.setup.append(&mut other.setup);
            self.errors.extend(other.errors.into_iter().map(|e| {
                let mut path = vec![prefix.clone()];
                path.extend(e.path);
                DuplicateProcedureKeyError { path, ..e }
            }));
            self.types.extend(&other.types);
            self.procedures
                .extend(other.procedures.into_iter().map(|(k, v)| {
                    let mut key = vec![prefix.clone()];
                    key.extend(k);
                    (key, v)
                }));
        }

        self
    }

    #[track_caller]
    pub fn merge(mut self, mut other: Self) -> Self {
        other.bake_policy();

        for (k, original) in other.procedures.iter() {
            if let Some(new) = self.procedures.get(k) {
                self.errors.push(DuplicateProcedureKeyError {
                    path: k.clone(),
                    original: original.location,
                    duplicate: new.location,
                });
            }
        }

        self.setup.append(&mut other.setup);
        self.procedures.extend(other.procedures.into_iter());
        self.types.extend(&other.types);
        self.errors.extend(other.errors);

        self
    }

    pub fn build(self) -> Result<(Procedures<TCtx>, Types), Vec<DuplicateProcedureKeyError>> {
        self.build_with_state_inner(State::default())
    }

    // pub fn build_with_state(
    //     self,
    //     state: State,
    // ) -> Result<(Procedures<TCtx>, Types), Vec<DuplicateProcedureKeyError>> {
    //     self.build_with_state_inner(state)
    // }

    fn build_with_state_inner(
        mut self,
        mut state: State,
    ) -> Result<(Procedures<TCtx>, Types), Vec<DuplicateProcedureKeyError>> {
        if self.errors.len() > 0 {
            return Err(self.errors);
        }

        self.bake_policy();

        for setup in self.setup {
            setup(&mut state);
        }

        // Run procedure-level setup hooks now that final nested keys are known.
        for (key, p) in self.procedures.iter_mut() {
            let full_key = get_flattened_name(key);
            for setup in p.setup.drain(..) {
                setup(&mut state, full_key.clone());
            }
        }
        let state = Arc::new(state);

        let mut procedure_types = BTreeMap::new();
        let procedures = self
            .procedures
            .into_iter()
            .map(|(key, p)| {
                let full_key = get_flattened_name(&key);
                let policy = p.policy;
                let (procedure, ty) = (p.inner)(full_key.clone(), state.clone(), &mut self.types);
                let procedure = procedure.with_policy(policy);

                let mut current = &mut procedure_types;
                // TODO: if `key.len()` is `0` we might run into issues here. It shouldn't but probs worth protecting.
                for part in &key[..(key.len() - 1)] {
                    let a = current
                        .entry(part.clone())
                        .or_insert_with(|| TypesOrType::Types(Default::default()));
                    match a {
                        TypesOrType::Type(_) => unreachable!(), // TODO: Confirm this is unreachable
                        TypesOrType::Types(map) => current = map,
                    }
                }
                current.insert(key[key.len() - 1].clone(), TypesOrType::Type(ty));

                (full_key, procedure)
            })
            .collect::<HashMap<_, _>>();

        Ok((
            Procedures::new(procedures, state),
            // TODO: Get rid of this and have `rspc-tracing` mount it
            // .with_logger(|event| println!("{event:?}")),
            Types {
                types: self.types,
                procedures: procedure_types,
            },
        ))
    }
}

impl<TCtx> fmt::Debug for Router<TCtx> {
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

impl<'a, TCtx> IntoIterator for &'a Router<TCtx> {
    type Item = (&'a Vec<Cow<'static, str>>, &'a ErasedProcedure<TCtx>);
    type IntoIter =
        std::collections::btree_map::Iter<'a, Vec<Cow<'static, str>>, ErasedProcedure<TCtx>>;

    fn into_iter(self) -> Self::IntoIter {
        self.procedures.iter()
    }
}

fn get_flattened_name(name: &Vec<Cow<'static, str>>) -> Cow<'static, str> {
    if name.len() == 1 {
        // By cloning we are ensuring we passthrough to the `Cow` to avoid cloning if this is a `&'static str`.
        // Doing `.join` will always produce a new `String` removing the `&'static str` optimization.
        name[0].clone()
    } else {
        name.join(".").to_string().into()
    }
}

pub struct DuplicateProcedureKeyError {
    path: Vec<Cow<'static, str>>,
    original: Location<'static>,
    duplicate: Location<'static>,
}

impl fmt::Debug for DuplicateProcedureKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Duplicate procedure at path {:?}. Original: {}:{}:{} Duplicate: {}:{}:{}",
            self.path,
            self.original.file(),
            self.original.line(),
            self.original.column(),
            self.duplicate.file(),
            self.duplicate.line(),
            self.duplicate.column()
        )
    }
}

impl fmt::Display for DuplicateProcedureKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DuplicateProcedureKeyError {}
