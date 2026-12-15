#![doc = include_str!("../middleware.md")]

mod into_middleware;
mod layer;
mod transform;

pub use layer::{DownstreamError, DownstreamErrorKind, Layer, LayerError, LayerNext, LayerOutput};
pub use transform::{Next, Transform};

pub(crate) use into_middleware::{IntoMiddleware, LayerMeta};
pub(crate) use layer::{error_type, CallHandler, MiddlewareErrorTypeFn, Root};
