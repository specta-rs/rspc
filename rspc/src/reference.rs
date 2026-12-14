//! Typed, router-independent descriptions of operations and their inputs.
use std::{
    any::{type_name, TypeId},
    collections::HashMap,
    marker::PhantomData,
};

use crate::{Procedure, State};

pub enum QueryKind {}
pub enum MutationKind {}
pub enum SubscriptionKind {}

/// Completed query, with its external input, emitted item and domain error.
pub type Query<C, I, O, E> = Procedure<C, I, O, E, QueryKind>;
/// Completed mutation.
pub type Mutation<C, I, O, E> = Procedure<C, I, O, E, MutationKind>;
/// Completed subscription. O is one emitted item.
pub type Subscription<C, I, O, E> = Procedure<C, I, O, E, SubscriptionKind>;

mod sealed {
    pub trait Definition {}
    pub trait Unary {}
    pub trait Factory {}
    impl<F, P> Factory for F
    where
        F: Fn() -> P,
        P: super::Definition,
    {
    }
}

/// The signature exposed to callers, before input and after output middleware.
pub trait Definition: sealed::Definition {
    type Context;
    type Input;
    type Output;
    type Error;
    type Kind;
}

impl<C, I, O, E, K> sealed::Definition for Procedure<C, I, O, E, K> {}
impl<C, I, O, E, K> Definition for Procedure<C, I, O, E, K> {
    type Context = C;
    type Input = I;
    type Output = O;
    type Error = E;
    type Kind = K;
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

/// A factory's identity within this process. Its public path belongs to the built router.
pub struct ProcedureRef<P> {
    pub(crate) id: TypeId,
    pub(crate) name: &'static str,
    marker: PhantomData<fn(P) -> P>,
}

impl<P> Copy for ProcedureRef<P> {}
impl<P> Clone for ProcedureRef<P> {
    fn clone(&self) -> Self {
        *self
    }
}

/// An owned input and a typed reference. Constructing it performs no I/O.
#[must_use = "a call describes a procedure and input without executing it"]
pub struct Call<P: Definition> {
    pub procedure: ProcedureRef<P>,
    pub input: P::Input,
}

impl<P: Definition> ProcedureRef<P> {
    pub fn at(self, input: P::Input) -> Call<P> {
        Call {
            procedure: self,
            input,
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
/// Only queries may be invalidated:
/// ```compile_fail,E0308
/// use rspc::{Invalidator, Mutation, ProcedureExt};
/// fn update() -> Mutation<(), u32, String, String> { todo!() }
/// fn check(changes: Invalidator<()>) { let _ = changes.invalidate(update.at(42)); }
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
    type Procedure: Definition;
    #[doc(hidden)]
    fn build_definition(&self) -> Self::Procedure;

    fn reference(self) -> ProcedureRef<Self::Procedure> {
        // Function pointers of the same signature have the same TypeId. Capturing
        // closures can also denote different operations with the same type.
        const {
            assert!(std::mem::size_of::<Self>() == 0, "pass a named procedure factory directly, without coercing to a function pointer or capturing state");
        }
        ProcedureRef {
            id: TypeId::of::<Self>(),
            name: type_name::<Self>(),
            marker: PhantomData,
        }
    }

    fn at(self, input: <Self::Procedure as Definition>::Input) -> Call<Self::Procedure> {
        self.reference().at(input)
    }
}

#[diagnostic::do_not_recommend]
impl<F, P> ProcedureExt for F
where
    F: Fn() -> P + 'static,
    P: Definition,
{
    type Procedure = P;

    fn build_definition(&self) -> P {
        self()
    }
}

pub(crate) struct Target {
    pub location: std::panic::Location<'static>,
    pub key: String,
    pub path: Vec<String>,
}
pub(crate) type Targets = HashMap<TypeId, Target>;

impl<P> ProcedureRef<P> {
    pub(crate) fn target(self, state: &State) -> Option<&Target> {
        state.get::<Targets>()?.get(&self.id)
    }

    /// Resolve against this router after nesting and merging. Returns None if unregistered.
    pub fn key(self, state: &State) -> Option<&str> {
        self.target(state).map(|target| target.key.as_str())
    }
}
