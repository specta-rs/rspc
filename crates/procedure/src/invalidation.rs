use std::sync::{Arc, Mutex};

/// A query path with an optional exact JSON input. Missing input means all variants.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Invalidation {
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
}

/// Shared between the mutation and its response driver, never between requests.
#[derive(Clone, Default, Debug)]
pub struct Invalidations(Arc<Mutex<Vec<Invalidation>>>);

impl Invalidations {
    /// A whole-procedure hint subsumes all exact hints for that procedure.
    pub fn push(&self, hint: Invalidation) {
        let mut hints = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if hints.iter().any(|entry| {
            entry.path == hint.path && (entry.input.is_none() || entry.input == hint.input)
        }) {
            return;
        }
        if hint.input.is_none() {
            hints.retain(|entry| entry.path != hint.path);
        }
        hints.push(hint);
    }

    pub fn take(&self) -> Vec<Invalidation> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
