//! Typed, router-independent descriptions of operations and their inputs.
use std::{
    any::{TypeId, type_name},
    borrow::Cow,
    collections::HashMap,
    marker::PhantomData,
};

use crate::{Procedure, State};

pub enum QueryKind {}
pub enum MutationKind {}
pub enum SubscriptionKind {}

/// Completed query, with its external input, emitted item and resolver error.
/// For all procedure kinds, factories keep the resolver's full error type for
/// inference. Their [`ProcedureRef`] exposes only [`crate::Failure::Public`].
pub type Query<C, I, O, E> = Procedure<C, I, O, E, QueryKind>;
/// Completed mutation.
pub type Mutation<C, I, O, E> = Procedure<C, I, O, E, MutationKind>;
/// Completed subscription. O is one emitted item.
pub type Subscription<C, I, O, E> = Procedure<C, I, O, E, SubscriptionKind>;

mod sealed {
    pub trait Unary {}
    pub trait Factory {}
    impl<F: Fn() -> super::Procedure<C, I, O, E, K>, C, I, O, E, K> Factory for F {}
}

#[diagnostic::on_unimplemented(
    message = "expected a query or mutation",
    note = "use TestCaller::collect for a finite subscription"
)]
pub trait Unary: sealed::Unary {
    const KIND: crate::ProcedureKind;
}
impl sealed::Unary for QueryKind {}
impl sealed::Unary for MutationKind {}
impl Unary for QueryKind {
    const KIND: crate::ProcedureKind = crate::ProcedureKind::Query;
}
impl Unary for MutationKind {
    const KIND: crate::ProcedureKind = crate::ProcedureKind::Mutation;
}

type Invariant<T> = PhantomData<fn(T) -> T>;

/// A procedure's identity within this process. Its public path belongs to the built router.
pub struct ProcedureRef<K, I, O, E> {
    pub(crate) id: TypeId,
    pub(crate) name: &'static str,
    marker: Invariant<(K, I, O, E)>,
}

impl<K, I, O, E> Copy for ProcedureRef<K, I, O, E> {}
impl<K, I, O, E> Clone for ProcedureRef<K, I, O, E> {
    fn clone(&self) -> Self {
        *self
    }
}

/// An owned input and a typed reference. Constructing it performs no I/O.
#[must_use = "a call describes a procedure and input without executing it"]
pub struct Call<K, I, O, E> {
    pub procedure: ProcedureRef<K, I, O, E>,
    pub input: I,
    pub(crate) last_event_id: Option<String>,
}

impl<I, O, E> Call<SubscriptionKind, I, O, E> {
    /// Resume after this event ID, as a reconnecting client would via `Last-Event-ID`.
    pub fn last_event_id(mut self, id: impl ToString) -> Self {
        self.last_event_id = Some(id.to_string());
        self
    }
}

impl<K, I, O, E> ProcedureRef<K, I, O, E> {
    pub(crate) fn named<Id: 'static, F: 'static>() -> Self {
        // Function pointers of the same signature have the same TypeId. Capturing
        // closures can also denote different operations with the same type.
        const {
            assert!(
                std::mem::size_of::<F>() == 0,
                "pass a named handler or factory directly, without coercing to a function pointer or capturing state"
            );
        }
        ProcedureRef {
            id: TypeId::of::<Id>(),
            name: type_name::<F>(),
            marker: PhantomData,
        }
    }

    pub fn at(self, input: I) -> Call<K, I, O, E> {
        Call {
            procedure: self,
            input,
            last_event_id: None,
        }
    }
}

/// Pass a named function directly, preserving its unique function item type.
///
/// Register the function itself.
/// ```compile_fail,E0277
/// use rspc::{Query, Router};
/// fn get() -> Query<(), u32, String, String> { todo!() }
/// let _ = Router::<()>::new().register("get", get());
/// ```
///
/// Wrong query input:
/// ```compile_fail,E0308
/// use rspc::{ProcedureExt, Query};
/// fn get() -> Query<(), u32, String, String> { todo!() }
/// let _ = get.at("42");
/// ```
///
/// Function pointers have lost the identity of the original factory:
/// ```compile_fail,E0080
/// use rspc::{ProcedureExt, Query};
/// fn get() -> Query<(), u32, String, String> { todo!() }
/// let f: fn() -> Query<(), u32, String, String> = get;
/// let _ = f.at(42);
/// ```
#[diagnostic::on_unimplemented(
    message = "expected a named rspc procedure factory",
    note = "pass the function itself, for example register(\"get\", get), without calling get()"
)]
pub trait ProcedureExt: sealed::Factory + Sized + 'static {
    type Context;
    type Input;
    type Output;
    type Error;
    type Kind;
    #[doc(hidden)]
    fn build_definition(&self) -> crate::ErasedProcedure<Self::Context>;

    fn reference(self) -> ProcedureRef<Self::Kind, Self::Input, Self::Output, Self::Error> {
        ProcedureRef::named::<Self, Self>()
    }

    fn at(self, input: Self::Input) -> Call<Self::Kind, Self::Input, Self::Output, Self::Error> {
        self.reference().at(input)
    }
}

#[diagnostic::do_not_recommend]
impl<C, I, O, E: crate::Failure, K, F: Fn() -> Procedure<C, I, O, E, K> + 'static> ProcedureExt
    for F
{
    type Context = C;
    type Input = I;
    type Output = O;
    type Error = E::Public;
    type Kind = K;
    fn build_definition(&self) -> crate::ErasedProcedure<C> {
        self().into()
    }
}

pub(crate) struct Target {
    pub location: std::panic::Location<'static>,
    pub key: Cow<'static, str>,
}
pub(crate) type Targets = HashMap<TypeId, Target>;

impl<K, I, O, E> ProcedureRef<K, I, O, E> {
    pub(crate) fn target(self, state: &State) -> Option<&Target> {
        state.get::<Targets>()?.get(&self.id)
    }

    /// Resolve against this router after nesting and merging. Returns None if unregistered.
    pub fn key(self, state: &State) -> Option<&str> {
        self.target(state).map(|target| target.key.as_ref())
    }
}
