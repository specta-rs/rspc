use std::{
    any::{Any, type_name},
    fmt,
};

use serde::de::DeserializeOwned;

use crate::{DeserializeError, DowncastError, ProcedureError};

/// Owned input that can cross asynchronous middleware before a procedure decodes it.
pub struct DynInput {
    inner: Repr,
    type_name: &'static str,
}

enum Repr {
    Value(Box<dyn Any + Send>),
    Json(String),
    Deserializer(Box<dyn erased_serde::Deserializer<'static> + Send>),
}

impl DynInput {
    /// Pass a transport-specific value to a custom input decoder.
    pub fn new_value<T: Send + 'static>(value: T) -> Self {
        Self {
            inner: Repr::Value(Box::new(value)),
            type_name: type_name::<T>(),
        }
    }

    /// Retain the original JSON for typed decoding, including locations and duplicate keys.
    /// The transport is responsible for validating JSON framing before dispatch.
    pub fn new_json(json: String) -> Self {
        Self {
            inner: Repr::Json(json),
            type_name: "JSON",
        }
    }

    pub(crate) fn new_deserializer<D: serde::Deserializer<'static> + Send + 'static>(
        input: D,
    ) -> Self {
        Self {
            inner: Repr::Deserializer(Box::new(<dyn erased_serde::Deserializer>::erase(input))),
            type_name: type_name::<D>(),
        }
    }

    /// Decode this input once, using the transport's original representation.
    pub fn deserialize<T: DeserializeOwned>(self) -> Result<T, ProcedureError> {
        match self.inner {
            Repr::Json(json) => serde_json::from_str(&json).map_err(DeserializeError::custom),
            Repr::Deserializer(mut de) => {
                erased_serde::deserialize(&mut *de).map_err(DeserializeError)
            }
            Repr::Value(_) => Err(DeserializeError::custom(format!(
                "attempted to deserialize from value '{}' but expected deserializer",
                self.type_name
            ))),
        }
        .map_err(Into::into)
    }

    /// Take ownership of a transport-specific value.
    pub fn value<T: 'static>(self) -> Result<T, ProcedureError> {
        let mismatch = |from| DowncastError {
            from,
            to: type_name::<T>(),
        };
        let Repr::Value(value) = self.inner else {
            return Err(mismatch(None).into());
        };
        value
            .downcast()
            .map(|value| *value)
            .map_err(|_| mismatch(Some(self.type_name)).into())
    }
}

impl fmt::Debug for DynInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.inner {
            Repr::Value(_) => "Value",
            Repr::Json(_) => "Json",
            Repr::Deserializer(_) => "Deserializer",
        };
        f.debug_struct("DynInput")
            .field("kind", &kind)
            .field("type_name", &self.type_name)
            .finish()
    }
}
