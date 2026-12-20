use std::{
    any::{Any, type_name},
    fmt,
};

use serde::Serialize;

use crate::ProcedureError;

/// TODO
pub struct DynOutput<'a> {
    inner: Repr<'a>,
    event_id: Option<&'a str>,
    pub(crate) type_name: &'static str,
}

enum Repr<'a> {
    Serialize(&'a (dyn erased_serde::Serialize + Send + Sync)),
    Value(&'a mut (dyn Any + Send)),
}

// TODO: `Debug`, etc traits

impl<'a> DynOutput<'a> {
    // TODO: We depend on the type of `T` can we either force it so this can be public?
    pub(crate) fn new_value<T: Send + 'static>(value: &'a mut T) -> Self {
        Self {
            inner: Repr::Value(value),
            event_id: None,
            type_name: type_name::<T>(),
        }
    }

    pub fn new_serialize<T: Serialize + Send + Sync>(value: &'a mut T) -> Self {
        Self {
            inner: Repr::Serialize(value),
            event_id: None,
            type_name: type_name::<T>(),
        }
    }

    /// Attach the optional event ID of a tracked subscription item.
    pub fn with_event_id(mut self, event_id: Option<&'a str>) -> Self {
        self.event_id = event_id;
        self
    }

    /// Optional event ID associated with a tracked subscription output.
    pub fn event_id(&self) -> Option<&'a str> {
        self.event_id
    }

    /// TODO
    pub fn as_serialize(self) -> Option<impl Serialize + Send + Sync + 'a> {
        match self.inner {
            Repr::Serialize(v) => Some(v),
            Repr::Value(_) => None,
        }
    }

    /// TODO
    pub fn as_value<T: Send + 'static>(self) -> Option<T> {
        match self.inner {
            Repr::Serialize(_) => None,
            Repr::Value(v) => v
                .downcast_mut::<Option<Result<T, ProcedureError>>>()?
                .take()
                .expect("unreachable")
                .ok(),
        }
    }
}

impl<'a> fmt::Debug for DynOutput<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.inner {
            Repr::Serialize(_) => "Serialize",
            Repr::Value(_) => "Value",
        };
        f.debug_struct("DynOutput")
            .field("kind", &kind)
            .field("type_name", &self.type_name)
            .finish()
    }
}
