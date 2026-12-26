use std::{any::Any, borrow::Cow, error, fmt};

use serde::{
    Serialize, Serializer,
    ser::{Error, SerializeStruct},
};

use crate::PrepareError;

// TODO: Discuss the stability guanrantees of the error handling system. Variant is fixed, message is not.

/// TODO
pub enum ProcedureError {
    /// Failed to find a procedure with the given name.
    NotFound,
    /// Attempted to deserialize a value but failed.
    Deserialize(DeserializeError),
    /// Attempting to downcast a value failed.
    Downcast(DowncastError),
    /// Call context or resume position preparation failed before execution.
    Preparation(PrepareError),
    /// An error occurred while running the procedure.
    Resolver(ResolverError),
    /// A typed error returned by a procedure middleware (`PROTOCOL.md` `middleware_error`).
    Middleware(ResolverError),
    /// The procedure unexpectedly unwinded.
    /// This happens when you panic inside a procedure.
    Unwind(Box<dyn Any + Send>),
    // /// An error occurred while serializing the response.
    // /// The error message can be provided should be omitted unless the client is trusted (Eg. Tauri).
    // Serializer(Option<String>), // TODO: Sort this out
}

impl ProcedureError {
    pub fn variant(&self) -> &'static str {
        match self {
            ProcedureError::NotFound => "NotFound",
            ProcedureError::Deserialize(_) => "Deserialize",
            ProcedureError::Downcast(_) => "Downcast",
            ProcedureError::Preparation(_) => "Preparation",
            ProcedureError::Resolver(_) => "Resolver",
            ProcedureError::Middleware(_) => "Middleware",
            ProcedureError::Unwind(_) => "ResolverPanic",
            // ProcedureError::Serializer(_) => "Serializer",
        }
    }

    /// A diagnostic for local use. An error source may contain private details.
    pub fn message(&self) -> Cow<'static, str> {
        match self {
            ProcedureError::NotFound => "procedure not found".into(),
            ProcedureError::Deserialize(err) => err.0.to_string().into(),
            ProcedureError::Downcast(err) => err.to_string().into(),
            ProcedureError::Preparation(PrepareError::BadContext { message, .. }) => {
                message.clone()
            }
            ProcedureError::Preparation(PrepareError::BadResume(msg)) => (*msg).into(),
            ProcedureError::Preparation(_) => "internal error".into(),
            ProcedureError::Resolver(err) | ProcedureError::Middleware(err)
                if err.status() >= 500 =>
            {
                "internal error".into()
            }
            ProcedureError::Resolver(err) => err
                .error()
                .map(|err| err.to_string().into())
                .unwrap_or("resolver error".into()),
            ProcedureError::Middleware(err) => err
                .error()
                .map(|err| err.to_string().into())
                .unwrap_or("middleware error".into()),
            ProcedureError::Unwind(_) => "resolver panic".into(),
            // ProcedureError::Serializer(err) => err
            //     .clone()
            //     .map(Into::into)
            //     .unwrap_or("serializer error".into()),
        }
    }
}

impl From<PrepareError> for ProcedureError {
    fn from(err: PrepareError) -> Self {
        ProcedureError::Preparation(err)
    }
}

impl From<ResolverError> for ProcedureError {
    fn from(err: ResolverError) -> Self {
        ProcedureError::Resolver(err)
    }
}

impl From<DeserializeError> for ProcedureError {
    fn from(err: DeserializeError) -> Self {
        ProcedureError::Deserialize(err)
    }
}

impl From<DowncastError> for ProcedureError {
    fn from(err: DowncastError) -> Self {
        ProcedureError::Downcast(err)
    }
}

impl fmt::Debug for ProcedureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // TODO: Proper format
        match self {
            Self::NotFound => write!(f, "NotFound"),
            Self::Deserialize(err) => write!(f, "Deserialize({err:?})"),
            Self::Downcast(err) => write!(f, "Downcast({err:?})"),
            Self::Preparation(err) => write!(f, "Preparation({err:?})"),
            Self::Resolver(err) => write!(f, "Resolver({err:?})"),
            Self::Middleware(err) => write!(f, "Middleware({err:?})"),
            Self::Unwind(err) => write!(f, "ResolverPanic({err:?})"),
            // Self::Serializer(err) => write!(f, "Serializer({err:?})"),
        }
    }
}

impl fmt::Display for ProcedureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl error::Error for ProcedureError {}

impl Serialize for ProcedureError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let ProcedureError::Resolver(err) | ProcedureError::Middleware(err) = self
            && err.status() < 500
        {
            return err.value().serialize(serializer);
        }

        let mut state = serializer.serialize_struct("ProcedureError", 3)?;
        state.serialize_field("~rspc", &true)?;
        state.serialize_field("variant", &self.variant())?;
        state.serialize_field("message", &self.message())?;
        state.end()
    }
}

/// Type-erased serializable domain or middleware error with an optional HTTP status (default 422).
pub struct ResolverError {
    inner: Box<dyn ErrorInternalExt>,
    status: u16,
}

impl ResolverError {
    /// Construct a [`ResolverError`] with the default status (`422`) and an optional source error.
    pub fn new<T: Serialize + Send + 'static, E: error::Error + Send + 'static>(
        value: T,
        source: Option<E>,
    ) -> Self {
        Self {
            inner: Box::new(ErrorInternal { value, err: source }),
            status: 422,
        }
    }

    /// Construct a [`ResolverError`] from a serializable error value with no underlying source error.
    pub fn from_value<T: Serialize + Send + 'static>(value: T) -> Self {
        Self::new(value, None::<std::convert::Infallible>)
    }

    /// Keep a failure's cause for local diagnostics without constructing a public error payload.
    pub fn internal(source: impl error::Error + Send + 'static) -> Self {
        Self::new((), Some(source)).with_status(500)
    }

    /// Override the status associated with this error (default `422`).
    ///
    /// Middleware can select a 4xx status. Domain errors use 422. For both, a status
    /// of 500 or higher suppresses the payload and produces a fixed Internal failure.
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    /// HTTP status code associated with this error (default `422`).
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Borrow the serializable error payload.
    pub fn value(&self) -> impl Serialize + '_ {
        self.inner.value()
    }

    /// Borrow the optional underlying Rust source error.
    pub fn error(&self) -> Option<&(dyn error::Error + Send + 'static)> {
        self.inner.error()
    }
}

impl fmt::Debug for ResolverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ResolverError({:?})", self.inner.debug())
    }
}

impl fmt::Display for ResolverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl error::Error for ResolverError {}

/// TODO
pub struct DeserializeError(pub(crate) erased_serde::Error);

impl DeserializeError {
    pub fn custom<T: fmt::Display>(err: T) -> Self {
        Self(erased_serde::Error::custom(err))
    }
}

impl fmt::Debug for DeserializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Deserialize({:?})", self.0)
    }
}

impl fmt::Display for DeserializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl error::Error for DeserializeError {}

/// TODO
pub struct DowncastError {
    // If `None`, the procedure was got a deserializer but expected a value.
    // else the name of the type that was provided by the caller.
    pub(crate) from: Option<&'static str>,
    // The type the procedure expected.
    pub(crate) to: &'static str,
}

impl fmt::Debug for DowncastError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Downcast(from: {:?}, to: {:?})", self.from, self.to)
    }
}

impl fmt::Display for DowncastError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl error::Error for DowncastError {}

struct ErrorInternal<T, E> {
    value: T,
    err: Option<E>,
}

trait ErrorInternalExt: Send {
    fn value(&self) -> &dyn erased_serde::Serialize;

    fn error(&self) -> Option<&(dyn error::Error + Send + 'static)>;

    fn debug(&self) -> Option<&dyn fmt::Debug>;
}

impl<T: Serialize + Send + 'static, E: error::Error + Send + 'static> ErrorInternalExt
    for ErrorInternal<T, E>
{
    fn value(&self) -> &dyn erased_serde::Serialize {
        &self.value
    }

    fn error(&self) -> Option<&(dyn error::Error + Send + 'static)> {
        self.err
            .as_ref()
            .map(|err| err as &(dyn error::Error + Send + 'static))
    }

    fn debug(&self) -> Option<&dyn fmt::Debug> {
        self.err.as_ref().map(|err| err as &dyn fmt::Debug)
    }
}
