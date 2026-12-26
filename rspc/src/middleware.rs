#![doc = include_str!("../middleware.md")]

mod into_middleware;
mod layer;
mod observe;
mod router_layer;
mod transform;

pub use layer::{
    DownstreamError, DownstreamErrorKind, Layer, LayerError, LayerNext, LayerOutput, rejection,
};
pub use observe::StreamObserver;
pub use transform::{Next, Transform};

pub(crate) use into_middleware::{IntoMiddleware, LayerMeta};
pub(crate) use layer::{
    CallHandler, Chain, LayerExec, LayerRun, MiddlewareErrorTypeFn, Root, error_type,
};
pub(crate) use router_layer::RouterLayer;
