use std::{panic::Location, time::Duration};

use rspc_procedure::{
    DynInput, ParsedContextHeaders, ProcedureStream, StreamFreshness,
    freshness::{
        __private::{push_static_evict, push_static_read, push_static_write},
        CursorStepper, DEFAULT_MAX_TAGS, Deps, FreshnessRuntime,
    },
};
use specta::{Types as SpectaTypes, datatype::DataType};

use crate::{
    Failure, FromContextHeader, ProcedureKind, ProcedureMeta,
    middleware::{LayerExec, LayerMeta, LayerRun, Root},
};

type Handler<C> =
    Box<dyn Fn(Root<C>, DynInput, ParsedContextHeaders) -> ProcedureStream + Send + Sync>;

#[derive(Default)]
pub(crate) struct ErasedFreshness {
    pub(crate) static_reads: Vec<String>,
    pub(crate) static_writes: Vec<String>,
    pub(crate) static_evicts: Vec<String>,
    pub(crate) has_deps: bool,
    pub(crate) cursor: Option<(crate::cursor::PendingCursor, Location<'static>)>,
    pub(crate) cursor_stepper: Option<CursorStepper>,
    pub(crate) next_page_location: Option<Location<'static>>,
    pub(crate) pagination_conflict: Option<Location<'static>>,
    pub(crate) max_age: Option<Duration>,
    pub(crate) unversioned: bool,
    pub(crate) is_change_feed: bool,
}

impl ErasedFreshness {
    pub(crate) fn is_configured(&self) -> bool {
        self.has_writes()
            || !self.static_reads.is_empty()
            || self.max_age.is_some()
            || self.unversioned
    }

    pub(crate) fn has_writes(&self) -> bool {
        !self.static_writes.is_empty() || !self.static_evicts.is_empty() || self.has_deps
    }
}

pub(crate) struct BoundFreshness {
    pub(crate) runtime: Option<FreshnessRuntime>,
    pub(crate) static_reads: Vec<String>,
    pub(crate) static_writes: Vec<String>,
    pub(crate) static_evicts: Vec<String>,
    pub(crate) max_age: Option<Duration>,
    pub(crate) unversioned: bool,
}

impl BoundFreshness {
    pub(crate) fn start(&self, meta: &mut ProcedureMeta) -> StreamFreshness {
        let runtime = self.runtime.as_ref();
        let deps = Deps::with_context(
            runtime.map_or(DEFAULT_MAX_TAGS, |r| r.max_tags),
            runtime.and_then(|r| r.changelog.clone()),
        );
        if meta.kind() == ProcedureKind::Query {
            for tag in &self.static_reads {
                push_static_read(&deps, tag.clone());
            }
        } else {
            for tag in &self.static_writes {
                push_static_write(&deps, tag.clone());
            }
            for tag in &self.static_evicts {
                push_static_evict(&deps, tag.clone());
            }
        }
        if self.unversioned {
            deps.unversioned();
        }
        meta.deps = Some(deps.clone());
        StreamFreshness {
            deps,
            runtime: self.runtime.clone(),
            max_age: self.max_age,
        }
    }
}

pub(crate) type BindHandler<C> =
    Box<dyn FnOnce(ProcedureMeta, Option<BoundFreshness>) -> Handler<C>>;

pub struct ErasedProcedure<TCtx> {
    pub(crate) invalid_layer_order: bool,
    pub(crate) layers: LayerMeta,
    pub(crate) factory: Option<(std::any::TypeId, Location<'static>)>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) resumable: bool,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) freshness: ErasedFreshness,
    pub(crate) signature: fn(&mut SpectaTypes) -> (DataType, DataType, DataType),
    pub(crate) bind: BindHandler<TCtx>,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`

impl<C: Send + 'static> ErasedProcedure<C> {
    pub(crate) fn wrap<B: Send + 'static, H: FromContextHeader, E: Failure + Send>(
        mut self,
        layer: &LayerExec<B, C, H, E>,
        setup: Vec<super::SetupHook>,
    ) -> ErasedProcedure<B> {
        let suppressed = self.layers.scope_layers > 0 && layer.binds_scope();
        self.layers.context(layer, setup);
        let bind: BindHandler<B> = match &layer.run {
            LayerRun::Scope { identity, .. } if suppressed => {
                let identity = *identity;
                Box::new(move |meta, freshness| {
                    let handler = (self.bind)(meta, freshness);
                    Box::new(move |ctx, input, parsed| handler(ctx.map(identity), input, parsed))
                })
            }
            run => {
                let layer = run.to_context_layer();
                Box::new(move |meta, freshness| {
                    let handler = (self.bind)(meta, freshness);
                    Box::new(move |ctx, input, parsed| {
                        handler(ctx.wrap(layer.clone()), input, parsed)
                    })
                })
            }
        };
        ErasedProcedure {
            invalid_layer_order: self.invalid_layer_order,
            layers: self.layers,
            factory: self.factory,
            location: self.location,
            kind: self.kind,
            resumable: self.resumable,
            policy: self.policy,
            freshness: self.freshness,
            signature: self.signature,
            bind,
        }
    }
}
