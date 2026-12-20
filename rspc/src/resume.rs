//! Opt-in resumable subscription primitives (`PROTOCOL.md` RESUME-01..06).

use std::{str::FromStr, sync::Arc};

/// The ID of the last tracked event the client received on a resumed subscription.
///
/// Accept `LastEventId` as the final parameter of a subscription handler whose stream yields
/// [`Tracked<T>`] items. On a fresh subscription [`Self::get`] returns `None`; on reconnect it
/// returns the validated `Last-Event-ID` value sent by the client.
///
/// ```rust
/// use futures_util::stream;
/// use rspc::{LastEventId, Router, Tracked};
///
/// async fn feed(
///     _: (),
///     room: String,
///     last: LastEventId,
/// ) -> Result<impl futures_util::Stream<Item = Result<Tracked<String>, String>>, String> {
///     let start: u64 = last.parse::<u64>().ok().flatten().unwrap_or(0);
///     Ok(stream::iter([Ok(Tracked::new(start + 1, room))]))
/// }
///
/// let _router = Router::<()>::new().subscription("chat.feed", feed);
/// ```
///
/// `LastEventId` cannot be used in a query or mutation:
/// ```compile_fail
/// use rspc::{LastEventId, Router};
/// async fn bad(_: (), _: LastEventId) -> Result<u32, String> { Ok(1) }
/// let _ = Router::<()>::new().query("bad", bad);
/// ```
///
/// `LastEventId` does not implement `Deserialize` (handler coherence depends on it):
/// ```compile_fail
/// fn assert_de<T: serde::de::DeserializeOwned>() {}
/// assert_de::<rspc::LastEventId>();
/// ```
///
/// A handler taking `LastEventId` must yield [`Tracked`] items:
/// ```compile_fail
/// use futures_util::{stream, Stream};
/// use rspc::{LastEventId, Router};
/// async fn bad(_: (), _: LastEventId) -> Result<impl Stream<Item = Result<u32, String>>, String> {
///     Ok(stream::iter([Ok(1)]))
/// }
/// let _ = Router::<()>::new().subscription("bad", bad);
/// ```
// Deliberately NOT `Deserialize` or `specta::Type`: handler dispatch relies on `LastEventId` not
// satisfying `ResolverInput`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LastEventId(pub(crate) Option<Arc<str>>);

impl LastEventId {
    /// Returns the client's last received event ID, or `None` on a fresh subscription.
    pub fn get(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// Parse the client's last received event ID using [`FromStr`].
    ///
    /// Returns `Ok(None)` on a fresh subscription, `Ok(Some(v))` when parsing succeeds, or
    /// `Err(err)` when the client supplied an ID that does not parse as `T`.
    pub fn parse<T: FromStr>(&self) -> Result<Option<T>, T::Err> {
        self.get().map(str::parse).transpose()
    }
}

/// One subscription item paired with an optional resume event ID (`PROTOCOL.md` RESUME-04).
///
/// Returning a stream of `Result<Tracked<T>, E>` marks the subscription as resumable:
/// - In generated TypeScript bindings, the item's payload type stays `T` (never `{ id, data }`)
///   and the procedure is marked `resumable: true`.
/// - Tracked items emit an out-of-band SSE `id:` line (or Tauri IPC `eventId` field).
/// - Ephemeral items created with [`Tracked::untracked`] emit no ID and leave the client's
///   checkpoint unchanged.
///
/// Event IDs must satisfy [`crate::is_valid_event_id`] (1–1,024 bytes of ASCII
/// `A-Z a-z 0-9 . _ ~ : + / = -`). Emitting an invalid ID terminates the stream with a fixed
/// `Internal` failure frame.
///
/// `Tracked<T>` cannot be returned from a query or mutation:
/// ```compile_fail
/// use rspc::{Router, Tracked};
/// async fn bad(_: ()) -> Result<Tracked<u32>, String> { Ok(Tracked::new(1, 42)) }
/// let _ = Router::<()>::new().query("bad", bad);
/// ```
///
/// `Tracked<T>` cannot be nested (`Tracked<Tracked<T>>`):
/// ```compile_fail
/// use futures_util::{stream, Stream};
/// use rspc::{Router, Tracked};
/// async fn bad(_: ()) -> Result<impl Stream<Item = Result<Tracked<Tracked<u32>>, String>>, String> {
///     Ok(stream::iter([Ok(Tracked::new(1, Tracked::new(2, 3)))]))
/// }
/// let _ = Router::<()>::new().subscription("bad", bad);
/// ```
///
/// `Tracked<T>` does not implement `Serialize` (output coherence depends on it):
/// ```compile_fail
/// fn assert_ser<T: serde::Serialize>() {}
/// assert_ser::<rspc::Tracked<u32>>();
/// ```
// Deliberately NOT `Serialize` or `specta::Type`: `ResolverOutput` coherence relies on `Tracked<T>`
// not hitting the blanket `Serialize + Type` implementation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tracked<T> {
    pub(crate) id: Option<String>,
    pub(crate) data: T,
}

impl<T> Tracked<T> {
    /// Pair a subscription item with its resume event ID.
    pub fn new(id: impl ToString, data: T) -> Self {
        Self {
            id: Some(id.to_string()),
            data,
        }
    }

    /// Emit an ephemeral item inside a resumable subscription without advancing the client's
    /// resume position.
    pub fn untracked(data: T) -> Self {
        Self { id: None, data }
    }

    /// Borrow the optional event ID attached to this item.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// Borrow the item payload.
    pub fn data(&self) -> &T {
        &self.data
    }

    /// Unwrap the item payload, discarding any event ID.
    pub fn into_data(self) -> T {
        self.data
    }

    /// Transform the item payload while preserving any attached event ID.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Tracked<U> {
        Tracked {
            id: self.id,
            data: f(self.data),
        }
    }
}
