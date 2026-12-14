use std::{borrow::Cow, collections::HashMap, fmt, ops::Deref, sync::Arc};

use crate::{Procedure, State};

pub struct Procedures<TCtx> {
    // TODO: Probally `Arc` around map and share that with `State`?
    procedures: HashMap<Cow<'static, str>, Procedure<TCtx>>,
    state: Arc<State>,
}

impl<TCtx> Procedures<TCtx> {
    // TODO: Work out this API. I'm concerned how `rspc_devtools` and `rspc_tracing` fit into this.
    // TODO: Also accept `Into` maybe?
    pub fn new(procedures: HashMap<Cow<'static, str>, Procedure<TCtx>>, state: Arc<State>) -> Self {
        Self { procedures, state }
    }

    /// Add a transport or tooling procedure without replacing a typed registration.
    /// Returns false if the key already exists.
    pub fn insert(&mut self, key: Cow<'static, str>, procedure: Procedure<TCtx>) -> bool {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.procedures.entry(key) {
            slot.insert(procedure);
            true
        } else {
            false
        }
    }

    pub fn state(&self) -> &Arc<State> {
        &self.state
    }
}

// TODO: Should this come back?? `State` makes it rough.
// impl<TCtx> From<HashMap<Cow<'static, str>, Procedure<TCtx>>> for Procedures<TCtx> {
//     fn from(procedures: HashMap<Cow<'static, str>, Procedure<TCtx>>) -> Self {
//         Self {
//             procedures: procedures.into_iter().map(|(k, v)| (k.into(), v)).collect(),
//         }
//     }
// }

impl<TCtx> Clone for Procedures<TCtx> {
    fn clone(&self) -> Self {
        Self {
            procedures: self.procedures.clone(),
            state: self.state.clone(),
        }
    }
}

impl<TCtx> From<&Procedures<TCtx>> for Procedures<TCtx> {
    fn from(val: &Procedures<TCtx>) -> Self {
        val.clone()
    }
}

impl<TCtx> fmt::Debug for Procedures<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.procedures.iter()).finish()
    }
}

impl<TCtx> IntoIterator for Procedures<TCtx> {
    type Item = (Cow<'static, str>, Procedure<TCtx>);
    type IntoIter = std::collections::hash_map::IntoIter<Cow<'static, str>, Procedure<TCtx>>;

    fn into_iter(self) -> Self::IntoIter {
        self.procedures.into_iter()
    }
}

// impl<TCtx> FromIterator<(Cow<'static, str>, Procedure<TCtx>)> for Procedures<TCtx> {
//     fn from_iter<I: IntoIterator<Item = (Cow<'static, str>, Procedure<TCtx>)>>(iter: I) -> Self {
//         Self(iter.into_iter().collect())
//     }
// }

// TODO: Is `Deref` okay for this usecase?
impl<TCtx> Deref for Procedures<TCtx> {
    type Target = HashMap<Cow<'static, str>, Procedure<TCtx>>;

    fn deref(&self) -> &Self::Target {
        &self.procedures
    }
}
