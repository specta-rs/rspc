use std::{any::type_name, fmt};

use rspc_procedure::{Invalidation, Invalidations, State};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::{ProcedureMeta, ProcedureRef, ProcedureTarget, QueryKind};

/// Which external inputs of a query a change affects.
pub enum Affected<I> {
    /// One exact input, including a serialized JSON null.
    One(I),
    /// Multiple exact inputs. An empty vector skips this query.
    Many(Vec<I>),
    /// Every input, including pages the mutation cannot enumerate.
    All,
}

// The wire has no wildcard across paths. At worst we need one family per
// subscribed query in addition to the mutation's bounded exact inputs.
const MAX_EVENT_INPUTS: usize = 64;

pub(crate) type EventRegistration = Box<dyn FnOnce(&mut State, Vec<String>)>;
type Mapper<E> = Box<dyn Fn(&E, &Invalidations) -> Result<(), InvalidationError> + Send + Sync>;

// State indexes this private type by TypeId, separately for each built router.
struct Subscribers<E>(Vec<Mapper<E>>);

pub(crate) fn subscribe<E: 'static, I: Serialize>(
    map: impl Fn(&E) -> Affected<I> + Send + Sync + 'static,
) -> EventRegistration {
    Box::new(move |state, path| {
        let subscribers = state.get_mut_or_init(|| Subscribers::<E>(Vec::new()));
        subscribers.0.push(Box::new(move |event, pending| {
            map(event).enqueue(&path, pending)
        }));
    })
}

impl<I: Serialize> Affected<I> {
    fn enqueue(&self, path: &[String], pending: &Invalidations) -> Result<(), InvalidationError> {
        let inputs = match self {
            Self::One(input) => std::slice::from_ref(input),
            Self::Many(inputs) => inputs.as_slice(),
            Self::All => {
                pending.push(Invalidation {
                    path: path.to_vec(),
                    collection: None,
                    input: None,
                });
                return Ok(());
            }
        };
        for input in inputs {
            let input = serde_json::to_value(input).map_err(InvalidationError::Input)?;
            let hint = Invalidation {
                path: path.to_vec(),
                collection: None,
                input: Some(input),
            };
            if !pending.push_bounded(hint, MAX_EVENT_INPUTS) {
                break;
            }
        }
        Ok(())
    }
}

pub(crate) fn subscribe_all<E: 'static>() -> EventRegistration {
    subscribe(|_: &E| Affected::<()>::All)
}

/// Declare a projection of a query's external input. The serialized key must be
/// a nonempty subset of its top-level JSON fields with identical names and
/// encodings (strings, booleans or safe integers). For example, flatten a
/// `Bucket` into a page alongside its cursor and use `type Key = Bucket`.
pub trait CollectionInput {
    type Key: Serialize;
}

pub(crate) struct CreatedDetail {
    pub target: (
        std::any::TypeId,
        &'static str,
        std::panic::Location<'static>,
    ),
    pub input: Box<rspc_procedure::DetailInput>,
}

impl CreatedDetail {
    #[track_caller]
    pub(crate) fn new<Q: ProcedureTarget<QueryKind, M>, M, O: serde::de::DeserializeOwned>(
        query: Q,
        input: impl Fn(&O) -> Q::Input + Send + Sync + 'static,
    ) -> Self
    where
        Q::Input: Serialize,
    {
        let target = query.into_ref();
        Self {
            target: (target.id, target.name, *std::panic::Location::caller()),
            input: Box::new(move |data, writer| {
                serde_json::from_str::<O>(data)
                    .is_ok_and(|result| serde_json::to_writer(writer, &input(&result)).is_ok())
            }),
        }
    }
}

/// A mutation-local collection of typed invalidation hints for the calling client.
pub struct Invalidator {
    meta: ProcedureMeta,
}

#[derive(Debug)]
pub enum InvalidationError {
    Unregistered(&'static str),
    /// No query in the built router subscribes to this event type.
    UnregisteredEvent(&'static str),
    Input(serde_json::Error),
}

impl fmt::Display for InvalidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unregistered(name) => write!(
                f,
                "unregistered query {name}, use Router::query for a handler or Router::register for a factory"
            ),
            Self::UnregisteredEvent(name) => write!(f, "no query subscribes to event {name}"),
            Self::Input(err) => write!(f, "cannot serialize query input: {err}"),
        }
    }
}

impl std::error::Error for InvalidationError {}

impl Invalidator {
    pub(crate) fn new(meta: ProcedureMeta) -> Self {
        Self { meta }
    }

    /// Map an event to hints for all subscribing queries in this router.
    /// No queries run here. Prepare the hints before committing a fallible write.
    /// Only successful mutations send hints, and a failed emission queues nothing.
    ///
    /// An event with no subscribers returns [InvalidationError::UnregisteredEvent].
    /// After 64 distinct exact inputs in the mutation queue, another event input
    /// widens its query to a whole family. Explicit hints remain available.
    pub fn emit<E: 'static>(&self, event: E) -> Result<(), InvalidationError> {
        let subscribers = self
            .meta
            .state()
            .get::<Subscribers<E>>()
            .ok_or(InvalidationError::UnregisteredEvent(type_name::<E>()))?;

        // Stage the entire event before touching the request queue. A later
        // mapper may fail to serialize even when earlier mappers succeeded.
        let pending = Invalidations::default();
        for map in &subscribers.0 {
            map(&event, &pending)?;
        }
        for hint in pending.take() {
            self.queue().push_bounded(hint, MAX_EVENT_INPUTS);
        }
        Ok(())
    }

    fn queue(&self) -> &Invalidations {
        self.meta
            .invalidations
            .as_ref()
            .expect("invalidating handler has a request queue")
    }

    /// Invalidate one exact query input. Its serialized form must match the client's input.
    ///
    /// If propagating errors, queue the hint before committing the write. Only
    /// successful mutations send hints to the calling client.
    ///
    /// ```compile_fail
    /// async fn get(_: (), id: u32) -> Result<u32, String> { Ok(id) }
    /// fn wrong(changes: rspc::Invalidator) { let _ = changes.invalidate(get, "1"); }
    /// ```
    pub fn invalidate<Q: ProcedureTarget<QueryKind, M>, M>(
        &self,
        query: Q,
        input: Q::Input,
    ) -> Result<(), InvalidationError>
    where
        Q::Input: Serialize,
    {
        let input = serde_json::to_value(input).map_err(InvalidationError::Input)?;
        self.push(query.into_ref(), Some(input), None)
    }

    /// Invalidate every page in one collection. Queue both keys before a move.
    /// Unsupported projections widen to a family, serialization errors are fallible.
    ///
    /// ```compile_fail,E0308
    /// #[derive(serde::Deserialize, specta::Type)]
    /// struct Page { project: String, cursor: u32 }
    /// #[derive(serde::Serialize)]
    /// struct Project { project: String }
    /// impl rspc::CollectionInput for Page { type Key = Project; }
    /// async fn list(_: (), _: Page) -> Result<(), String> { Ok(()) }
    /// fn wrong(changes: rspc::Invalidator) { let _ = changes.invalidate_collection(list, 1); }
    /// ```
    pub fn invalidate_collection<Q: ProcedureTarget<QueryKind, M>, M>(
        &self,
        query: Q,
        key: <Q::Input as CollectionInput>::Key,
    ) -> Result<(), InvalidationError>
    where
        Q::Input: CollectionInput,
    {
        let key = serde_json::to_value(key).map_err(InvalidationError::Input)?;
        let collection = match key {
            Value::Object(fields)
                if !fields.is_empty()
                    && fields.values().all(|v| {
                        v.is_string()
                            || v.is_boolean()
                            || v.as_i64().is_some_and(|n| n.unsigned_abs() < (1 << 53))
                    }) =>
            {
                Some(fields)
            }
            _ => None,
        };
        self.push(query.into_ref(), None, collection)
    }

    /// Invalidate every cached input for a query.
    pub fn invalidate_all<Q: ProcedureTarget<QueryKind, M>, M>(
        &self,
        query: Q,
    ) -> Result<(), InvalidationError> {
        self.push(query.into_ref(), None, None)
    }

    fn push<I, O, E>(
        &self,
        query: ProcedureRef<QueryKind, I, O, E>,
        input: Option<Value>,
        collection: Option<Map<String, Value>>,
    ) -> Result<(), InvalidationError> {
        let target = query
            .target(self.meta.state())
            .ok_or(InvalidationError::Unregistered(query.name))?;
        self.queue().push(Invalidation {
            path: target.path.clone(),
            collection,
            input,
        });
        Ok(())
    }
}
