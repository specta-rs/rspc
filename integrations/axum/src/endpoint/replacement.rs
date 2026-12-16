use std::{collections::HashMap, fmt, sync::Arc};

use rspc_procedure::{ConcurrencyLimit, ProcedureKind, Procedures};
use tokio::sync::watch;

use super::{EndpointConfig, ShutdownHandle, ShutdownState};

/// Single publisher for a [replaceable endpoint](crate::Endpoint::mount_replaceable).
/// Dropping the publisher leaves the last generation serving.
pub struct ReplacementHandle<TCtx, TCtxFn> {
    pub(super) current: watch::Sender<Arc<EndpointConfig<TCtx, TCtxFn>>>,
}

/// The replacement changed the mutation set, supervision or concurrency scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompatibleMutations;

impl fmt::Display for IncompatibleMutations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "replacement requires the same mutation paths, supervision and concurrency scopes",
        )
    }
}

impl std::error::Error for IncompatibleMutations {}

impl<TCtx, TCtxFn> ReplacementHandle<TCtx, TCtxFn> {
    /// Snapshot the current generation, e.g. for final shutdown.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            state: self.current.borrow().shutdown.clone(),
        }
    }

    /// Publish new handlers and start draining the retired generation. Use
    /// [ShutdownHandle::drain_timeout] on the returned handle to await cleanup.
    /// A request stays on its original generation and is never replayed.
    ///
    /// Mutation paths, effective supervision, limit settings and groups of
    /// mutations sharing a cap must match. A mismatch leaves the endpoint live
    /// and unchanged. Rebuilt procedures reuse the original mutation permits.
    /// Keep application pools and counters in the shared context factory.
    pub fn replace(
        &mut self,
        procedures: Procedures<TCtx>,
    ) -> Result<ShutdownHandle, IncompatibleMutations> {
        let old = self.current.borrow().clone();
        let procedures = retain_limits(&old, procedures)?;
        let mut next = Arc::new(EndpointConfig {
            procedures,
            shutdown: Arc::new(ShutdownState::new()),
            shared: old.shared.clone(),
        });
        // Close the old gate and publish under the same lock used for snapshots.
        // No application code, destructors or shutdown wakeups under this lock.
        self.current.send_modify(|current| {
            current.shutdown.close_admission();
            std::mem::swap(current, &mut next);
        });
        let retired = ShutdownHandle {
            state: old.shutdown.clone(),
        };
        retired.begin_drain();
        Ok(retired)
    }
}

fn retain_limits<TCtx, TCtxFn>(
    old: &EndpointConfig<TCtx, TCtxFn>,
    next: Procedures<TCtx>,
) -> Result<Procedures<TCtx>, IncompatibleMutations> {
    let mut remaining = old
        .procedures
        .values()
        .filter(|p| p.kind() == ProcedureKind::Mutation)
        .count();
    let mut forward = HashMap::new();
    let mut reverse = HashMap::new();
    let state = next.state().clone();
    let mut procedures = HashMap::with_capacity(next.len());
    for (key, mut procedure) in next {
        if procedure.kind() == ProcedureKind::Mutation {
            let prior = old
                .procedures
                .get(&key)
                .filter(|p| p.kind() == ProcedureKind::Mutation)
                .ok_or(IncompatibleMutations)?
                .policy();
            remaining -= 1;
            let policy = procedure.policy();
            if policy
                .supervise_mutations
                .unwrap_or(old.supervise_mutations)
                != prior.supervise_mutations.unwrap_or(old.supervise_mutations)
            {
                return Err(IncompatibleMutations);
            }
            use ConcurrencyLimit::*;
            match (
                &prior.max_concurrent_mutations,
                &policy.max_concurrent_mutations,
            ) {
                (Inherit, Inherit) | (Unlimited, Unlimited) => {}
                (Limited(a), Limited(b)) => {
                    // A bijection prevents splitting or merging a shared router cap,
                    // even if all the individual numeric limits are identical.
                    let (from, to) = (Arc::as_ptr(a), Arc::as_ptr(b));
                    if a.limit() != b.limit()
                        || *forward.entry(from).or_insert(to) != to
                        || *reverse.entry(to).or_insert(from) != from
                    {
                        return Err(IncompatibleMutations);
                    }
                    procedure = procedure.with_max_concurrent_mutations(Limited(a.clone()));
                }
                _ => return Err(IncompatibleMutations),
            }
        }
        procedures.insert(key, procedure);
    }
    if remaining != 0 {
        return Err(IncompatibleMutations);
    }
    Ok(Procedures::new(procedures, state))
}
