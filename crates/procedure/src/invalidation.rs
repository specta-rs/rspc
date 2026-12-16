use std::sync::{Arc, Mutex};

/// A query path with an exact input, a field projection, or neither (all variants).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Invalidation {
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(rename = "collectionV1", skip_serializing_if = "Option::is_none")]
    pub collection: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Invalidation {
    fn family(&self) -> bool {
        self.input.is_none() && self.collection.is_none()
    }

    /// Inline refreshes require a positive match, including every projected field.
    pub fn matches_input(&self, input: &serde_json::Value) -> bool {
        self.input.as_ref().is_none_or(|v| v == input)
            && self.collection.as_ref().is_none_or(|key| {
                key.iter()
                    .all(|(field, value)| input.get(field) == Some(value))
            })
    }
}

/// Shared between the mutation and its response driver, never between requests.
#[derive(Clone, Default, Debug)]
pub struct Invalidations(Arc<Mutex<Vec<Invalidation>>>);

impl Invalidations {
    /// A whole-procedure hint subsumes all exact hints for that procedure.
    pub fn push(&self, hint: Invalidation) {
        self.push_bounded(hint, usize::MAX);
    }

    /// If one more distinct exact input would exceed the queue's budget, cover
    /// its entire path instead. Returns false once the path is fully covered.
    pub fn push_bounded(&self, mut hint: Invalidation, max_exact: usize) -> bool {
        let mut hints = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut exact = 0;
        let mut collections = 0;
        for entry in hints.iter() {
            if entry.path == hint.path {
                collections += usize::from(entry.collection.is_some());
                if entry.family() || entry == &hint {
                    return !entry.family();
                }
            }
            exact += usize::from(entry.input.is_some());
        }
        if exact >= max_exact {
            hint.input = None;
        }
        if collections >= 32 && hint.collection.is_some() {
            hint.collection = None;
        }
        if hint.family() {
            hints.retain(|entry| entry.path != hint.path);
        }
        let precise = hint.input.is_some();
        hints.push(hint);
        precise
    }

    pub fn take(&self) -> Vec<Invalidation> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
