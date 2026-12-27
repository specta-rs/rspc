//! HTTP transport context mapping, CORS header derivation, and plan compilation (`PROTOCOL.md`
//! section 8).

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::Arc,
};

use http::{HeaderMap, HeaderName, Response, header};
use rspc_procedure::{
    CallContext, ContextArg, ContextEntry, ContextErrorReason, ContextSpec, ParsedContext,
    PrepareError, PreparedCall, Procedure, Procedures, is_valid_context_key,
};
use rspc_protocol::Frame;

use crate::{
    RSPC_ETAG_HEADER,
    context::{
        HeaderLookupResult, HeaderMapLookup, HttpContextBinding, HttpScheme, default_header_name,
        is_reserved_header_name, is_valid_header_name, strip_bearer_prefix,
    },
    request::extract_last_event_id,
    response::frame_response,
};

/// Upload metadata header name (`PROTOCOL.md` / `docs/http-upload.md`).
pub const RSPC_UPLOAD_HEADER: &str = "x-rspc-upload";

/// Configuration error detected when compiling or binding an [`HttpContext`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpContextError {
    /// [`CallContext::KEY`] is not a valid context key. Routers check this too, but keys declared
    /// only by file routes first reach validation here.
    InvalidKey {
        key: &'static str,
        type_name: &'static str,
    },
    /// A [`CallContext`] with `SENSITIVE = true` (the default) was not explicitly mapped via
    /// `.bearer::<C>()`, `.api_key::<C>(header)`, `.header::<C>(header)`, or
    /// `.default_header::<C>()`.
    SensitiveContextUnmapped {
        key: &'static str,
        type_name: &'static str,
    },
    /// An explicit HTTP header name was empty, uppercase, or not a valid RFC 9110 token.
    InvalidHeaderName { key: &'static str, header: String },
    /// An explicit HTTP header name is Fetch-forbidden, protocol-owned, or uses `x-rspc-*`.
    ReservedHeaderName { key: &'static str, header: String },
    /// The same [`CallContext::KEY`] was configured more than once on one [`HttpContext`].
    DuplicateKeyMapping { key: &'static str },
    /// Two different [`CallContext`] keys resolved to the same HTTP header name.
    HeaderCollision {
        header: String,
        first_key: &'static str,
        second_key: &'static str,
    },
    /// A mapped [`CallContext`] type did not match the Rust type registered under the same `KEY`.
    ConflictingContextType {
        key: &'static str,
        first_type: &'static str,
        second_type: &'static str,
    },
    /// A key was configured on [`HttpContext`] but no procedure or included route declares it.
    UnusedMapping {
        key: &'static str,
        type_name: &'static str,
    },
}

impl fmt::Display for HttpContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey { key, type_name } => write!(
                f,
                "invalid CallContext key '{key}' ({type_name}): expected 1..=64 ASCII characters starting with a-z, ending with alphanumeric, using only alphanumerics or single interior '-', '_', '.' separators, and not a reserved JavaScript identifier"
            ),
            Self::SensitiveContextUnmapped { key, type_name } => write!(
                f,
                "sensitive CallContext '{key}' ({type_name}) must be explicitly mapped on HttpContext via .bearer::<T>(), .api_key::<T>(header), .header::<T>(header), or .default_header::<T>()"
            ),
            Self::InvalidHeaderName { key, header } => write!(
                f,
                "invalid HTTP header name '{header}' for CallContext '{key}': expected a lowercase HTTP token"
            ),
            Self::ReservedHeaderName { key, header } => write!(
                f,
                "HTTP header '{header}' for CallContext '{key}' is reserved or forbidden by Fetch"
            ),
            Self::DuplicateKeyMapping { key } => {
                write!(
                    f,
                    "CallContext '{key}' was mapped more than once on HttpContext"
                )
            }
            Self::HeaderCollision {
                header,
                first_key,
                second_key,
            } => write!(
                f,
                "HTTP header '{header}' is mapped to both '{first_key}' and '{second_key}'"
            ),
            Self::ConflictingContextType {
                key,
                first_type,
                second_type,
            } => write!(
                f,
                "CallContext key '{key}' is bound to conflicting Rust types '{first_type}' and '{second_type}'"
            ),
            Self::UnusedMapping { key, type_name } => write!(
                f,
                "HttpContext mapped '{key}' ({type_name}), which is not declared by any procedure or included route"
            ),
        }
    }
}

impl std::error::Error for HttpContextError {}

#[derive(Clone)]
struct PendingMapping {
    spec: ContextSpec,
    header: Option<String>,
    scheme: HttpScheme,
}

/// Transport-level builder mapping transport-neutral [`CallContext`] keys to HTTP headers and
/// authentication schemes (`PROTOCOL.md` section 8).
#[derive(Clone, Default)]
pub struct HttpContext {
    mappings: Vec<PendingMapping>,
    extra_entries: Vec<ContextEntry>,
    has_uploads: bool,
}

impl fmt::Debug for HttpContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpContext")
            .field("mappings", &self.mappings.len())
            .field("extra_entries", &self.extra_entries.len())
            .field("has_uploads", &self.has_uploads)
            .finish()
    }
}

impl HttpContext {
    /// Create an empty HTTP context configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Map `C` to `Authorization: Bearer <token>`.
    ///
    /// Missing or invalid values return HTTP `401 Unauthorized` (`BadContext`). The `"Bearer "`
    /// prefix is stripped before calling `CallContext::parse`.
    pub fn bearer<C: CallContext>(mut self) -> Self {
        self.mappings.push(PendingMapping {
            spec: ContextEntry::of::<C>(false).spec,
            header: Some("authorization".to_owned()),
            scheme: HttpScheme::Bearer,
        });
        self
    }

    /// Map `C` to a named API-key credential header.
    ///
    /// Missing or invalid values return HTTP `401 Unauthorized` (`BadContext`).
    pub fn api_key<C: CallContext>(mut self, header: impl Into<String>) -> Self {
        self.mappings.push(PendingMapping {
            spec: ContextEntry::of::<C>(false).spec,
            header: Some(header.into()),
            scheme: HttpScheme::ApiKey,
        });
        self
    }

    /// Map `C` to an ordinary HTTP header (`400 Bad Request` on missing or invalid).
    pub fn header<C: CallContext>(mut self, header: impl Into<String>) -> Self {
        self.mappings.push(PendingMapping {
            spec: ContextEntry::of::<C>(false).spec,
            header: Some(header.into()),
            scheme: HttpScheme::Header,
        });
        self
    }

    /// Explicitly map `C` to its default `x-rspc-ctx-<kebab>` header (`400 Bad Request` on missing
    /// or invalid). Required for `SENSITIVE = true` keys that intentionally use the default header.
    pub fn default_header<C: CallContext>(mut self) -> Self {
        self.mappings.push(PendingMapping {
            spec: ContextEntry::of::<C>(false).spec,
            header: None,
            scheme: HttpScheme::Header,
        });
        self
    }

    /// Apply a reusable configuration function to this builder.
    pub fn with(self, f: impl FnOnce(Self) -> Self) -> Self {
        f(self)
    }

    /// Include additional [`ContextArg`] declarations (for example from HTTP file upload or
    /// download routes) so they are validated and included in [`HttpMapping::request_headers`].
    pub fn include_context<H: ContextArg>(mut self) -> Self {
        H::entries(&mut self.extra_entries);
        self
    }

    /// Include additional [`ContextEntry`] declarations (for example from `FileBindings`).
    pub fn include_entries(mut self, entries: &[ContextEntry]) -> Self {
        self.extra_entries.extend_from_slice(entries);
        self
    }

    /// Include the `x-rspc-upload` header in [`HttpMapping::request_headers`] for CORS allow-lists.
    pub fn include_uploads(mut self, enabled: bool) -> Self {
        self.has_uploads = enabled;
        self
    }

    /// Build a standalone [`HttpMapping`] covering only the entries added via
    /// [`Self::include_context`] / [`Self::include_entries`].
    pub fn build_mapping(self) -> Result<HttpMapping, HttpContextError> {
        let specs: Vec<ContextSpec> = self.extra_entries.iter().map(|e| e.spec).collect();
        self.resolve(&specs, false, false)
    }

    /// Validate all declared context keys on `procedures` (plus any included entries) and bind
    /// them into [`HttpRoutes`] ready for an HTTP integration endpoint.
    pub fn bind<TCtx>(
        self,
        procedures: Procedures<TCtx>,
    ) -> Result<HttpRoutes<TCtx>, HttpContextError> {
        let has_resumable = procedures.values().any(|p| p.is_resumable());
        let has_freshness = procedures.values().any(|p| p.freshness().enabled);
        let specs: Vec<ContextSpec> = procedures
            .values()
            .flat_map(|p| p.context().iter().map(|e| e.spec))
            .chain(self.extra_entries.iter().map(|e| e.spec))
            .collect();
        let mapping = self.resolve(&specs, has_resumable, has_freshness)?;
        Ok(HttpRoutes {
            procedures,
            mapping,
        })
    }

    /// Validate all declared context keys on a compiled [`rspc::RouterPlan`] without running setup
    /// hooks.
    #[cfg(feature = "router")]
    #[cfg_attr(docsrs, doc(cfg(feature = "router")))]
    pub fn compile<TCtx>(
        self,
        plan: rspc::RouterPlan<TCtx>,
    ) -> Result<HttpPlan<TCtx>, HttpContextError> {
        let has_resumable = plan.contract().procedures().iter().any(|p| p.resumable);
        let has_freshness = plan.contract().freshness_enabled();
        let specs: Vec<ContextSpec> = plan
            .context_entries()
            .map(|e| e.spec)
            .chain(self.extra_entries.iter().map(|e| e.spec))
            .collect();
        let mapping = self.resolve(&specs, has_resumable, has_freshness)?;
        Ok(HttpPlan { plan, mapping })
    }

    /// Validate all declared context keys on compiled [`rspc::Types`] to produce an
    /// [`HttpMapping`] for tooling such as OpenAPI or TypeScript export.
    #[cfg(feature = "router")]
    #[cfg_attr(docsrs, doc(cfg(feature = "router")))]
    pub fn validate_contract(self, types: &rspc::Types) -> Result<HttpMapping, HttpContextError> {
        let has_resumable = types.procedures().iter().any(|p| p.resumable);
        let has_freshness = types.freshness_enabled();
        let specs: Vec<ContextSpec> = types
            .context_specs()
            .into_iter()
            .chain(self.extra_entries.iter().map(|e| e.spec))
            .collect();
        self.resolve(&specs, has_resumable, has_freshness)
    }

    fn resolve(
        self,
        declared_specs: &[ContextSpec],
        has_resumable: bool,
        has_freshness: bool,
    ) -> Result<HttpMapping, HttpContextError> {
        // Deduplicate declared specs and verify type consistency across procedures + file routes.
        let mut declared: BTreeMap<&'static str, ContextSpec> = BTreeMap::new();
        for &spec in declared_specs {
            if !is_valid_context_key(spec.key) {
                return Err(HttpContextError::InvalidKey {
                    key: spec.key,
                    type_name: spec.type_name,
                });
            }
            if let Some(prev) = declared.get(spec.key) {
                if !prev.same_declaration(&spec) {
                    return Err(HttpContextError::ConflictingContextType {
                        key: spec.key,
                        first_type: prev.type_name,
                        second_type: spec.type_name,
                    });
                }
            } else {
                declared.insert(spec.key, spec);
            }
        }

        // Validate explicit mappings.
        let mut explicit: HashMap<&'static str, PendingMapping> = HashMap::new();
        for pending in self.mappings {
            let key = pending.spec.key;
            if explicit.contains_key(key) {
                return Err(HttpContextError::DuplicateKeyMapping { key });
            }
            if let Some(header) = &pending.header {
                if !is_valid_header_name(header) {
                    return Err(HttpContextError::InvalidHeaderName {
                        key,
                        header: header.clone(),
                    });
                }
                if is_reserved_header_name(header) {
                    return Err(HttpContextError::ReservedHeaderName {
                        key,
                        header: header.clone(),
                    });
                }
            }
            let Some(reg) = declared.get(key) else {
                return Err(HttpContextError::UnusedMapping {
                    key,
                    type_name: pending.spec.type_name,
                });
            };
            if !reg.same_declaration(&pending.spec) {
                return Err(HttpContextError::ConflictingContextType {
                    key,
                    first_type: reg.type_name,
                    second_type: pending.spec.type_name,
                });
            }
            explicit.insert(key, pending);
        }

        // Build final deterministic bindings in sorted key order and check header collisions.
        let mut bindings = Vec::with_capacity(declared.len());
        let mut by_key = HashMap::with_capacity(declared.len());
        let mut header_owner: HashMap<String, &'static str> =
            HashMap::with_capacity(declared.len());

        for (key, spec) in declared {
            let (header, scheme) = match explicit.remove(key) {
                Some(pending) => (
                    pending
                        .header
                        .unwrap_or_else(|| default_header_name(spec.key)),
                    pending.scheme,
                ),
                None if spec.sensitive => {
                    return Err(HttpContextError::SensitiveContextUnmapped {
                        key: spec.key,
                        type_name: spec.type_name,
                    });
                }
                None => (default_header_name(spec.key), HttpScheme::Header),
            };
            if let Some(&first_key) = header_owner.get(&header) {
                return Err(HttpContextError::HeaderCollision {
                    header,
                    first_key,
                    second_key: key,
                });
            }
            header_owner.insert(header.clone(), key);
            let idx = bindings.len();
            bindings.push(HttpContextBinding {
                key,
                header,
                scheme,
                sensitive: spec.sensitive,
            });
            by_key.insert(key, idx);
        }

        Ok(HttpMapping(Arc::new(HttpMappingInner {
            #[cfg(feature = "router")]
            route_requirements: {
                // The same key may be optional on one file route and required on another.
                let mut required = BTreeMap::new();
                for entry in self.extra_entries {
                    *required.entry(entry.spec.key).or_default() |= entry.spec.required;
                }
                required
            },
            bindings,
            by_key,
            has_resumable,
            has_freshness,
            has_uploads: self.has_uploads,
        })))
    }
}

/// A ready failure response, with detail for the server log that must not reach the client.
pub type PrepareRejection = (Response<Vec<u8>>, Option<String>);

#[derive(Default)]
struct HttpMappingInner {
    #[cfg(feature = "router")]
    route_requirements: BTreeMap<&'static str, bool>,
    bindings: Vec<HttpContextBinding>,
    by_key: HashMap<&'static str, usize>,
    has_resumable: bool,
    has_freshness: bool,
    has_uploads: bool,
}

/// Immutable, validated HTTP header mapping shared by endpoints, file routes, CORS setup, and
/// contract exporters.
#[derive(Clone)]
pub struct HttpMapping(Arc<HttpMappingInner>);

impl fmt::Debug for HttpMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpMapping")
            .field("bindings", &self.0.bindings)
            .field("has_resumable", &self.0.has_resumable)
            .field("has_freshness", &self.0.has_freshness)
            .field("has_uploads", &self.0.has_uploads)
            .finish()
    }
}

impl HttpMapping {
    /// An empty mapping with no context keys.
    pub fn empty() -> Self {
        Self(Arc::default())
    }

    /// All resolved context bindings in deterministic key order.
    pub fn bindings(&self) -> &[HttpContextBinding] {
        &self.0.bindings
    }

    /// Look up the resolved binding for a [`CallContext::KEY`].
    pub fn binding(&self, key: &str) -> Option<&HttpContextBinding> {
        self.0.by_key.get(key).map(|&idx| &self.0.bindings[idx])
    }

    /// Look up the lowercase HTTP header name for a [`CallContext::KEY`].
    pub fn header_for(&self, key: &str) -> Option<&str> {
        self.binding(key).map(|b| b.header.as_str())
    }

    /// Iterate over the HTTP header names corresponding to `entries` (for `Vary`).
    pub fn header_names_for<'a>(
        &'a self,
        entries: &'a [ContextEntry],
    ) -> impl Iterator<Item = &'a str> {
        entries.iter().filter_map(|e| self.header_for(e.spec.key))
    }

    /// Compute the HTTP status code for a `BadContext` rejection on `key`.
    pub fn status_for(&self, key: Option<&str>, reason: ContextErrorReason) -> u16 {
        match reason {
            ContextErrorReason::Missing | ContextErrorReason::Invalid => {
                if key
                    .and_then(|k| self.binding(k))
                    .is_some_and(|b| b.scheme.is_auth())
                {
                    401
                } else {
                    400
                }
            }
            ContextErrorReason::Duplicate
            | ContextErrorReason::Unknown
            | ContextErrorReason::TooLarge => 400,
        }
    }

    /// Return the full CORS `Access-Control-Allow-Headers` allow-list required by this HTTP
    /// deployment (always includes `content-type`, all context headers, and protocol headers when
    /// enabled).
    pub fn request_headers(&self) -> Vec<HeaderName> {
        let mut out = vec![header::CONTENT_TYPE];
        let mut push_unique = |name: HeaderName| {
            if !out.contains(&name) {
                out.push(name);
            }
        };
        for binding in &self.0.bindings {
            if let Ok(name) = HeaderName::from_bytes(binding.header.as_bytes()) {
                push_unique(name);
            }
        }
        if self.0.has_resumable {
            push_unique(HeaderName::from_static("last-event-id"));
        }
        if self.0.has_freshness {
            push_unique(HeaderName::from_static(RSPC_ETAG_HEADER));
        }
        if self.0.has_uploads {
            push_unique(HeaderName::from_static(RSPC_UPLOAD_HEADER));
        }
        out
    }

    /// Extract `Last-Event-ID` and all declared [`CallContext`] headers from `headers`, preparing
    /// a single-use [`PreparedCall`] before admission or application code runs (`PROTOCOL.md`
    /// ORD-01, CTX-03, RESUME-03).
    pub fn prepare<TCtx>(
        &self,
        procedure: &Procedure<TCtx>,
        headers: &HeaderMap,
    ) -> Result<PreparedCall<TCtx>, PrepareRejection> {
        // ORD-01 step 5a: a bad resume position wins over bad context.
        let last_event_id = extract_last_event_id(headers, procedure.is_resumable())
            .map_err(|resp| (resp, None))?;
        let pairs = self.extract_pairs(procedure.context(), headers)?;
        procedure
            .prepare(pairs, last_event_id.as_deref())
            .map_err(|err| self.prepare_error_response(err))
    }

    /// Extract and parse a standalone [`ContextArg`] (for example in HTTP upload/download routes).
    pub fn extract_arg<H: ContextArg>(&self, headers: &HeaderMap) -> Result<H, PrepareRejection> {
        let mut entries = Vec::new();
        H::entries(&mut entries);
        let pairs = self.extract_pairs(&entries, headers)?;
        let mut parsed = ParsedContext::prepare(&entries, pairs, None)
            .map_err(|err| self.prepare_error_response(err))?;
        H::extract(&mut parsed)
            .map_err(|msg| self.prepare_error_response(PrepareError::Internal(msg)))
    }

    /// Convert resolved bindings into the map expected by `rspc::Typescript::with_http_context`.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn typescript_bindings(&self) -> rspc::HttpContextBindings {
        self.context_bindings()
    }

    /// The mapping as contract tooling sees it.
    #[cfg(feature = "router")]
    fn context_bindings(&self) -> rspc::HttpContextBindings {
        self.0
            .bindings
            .iter()
            .map(|b| {
                (
                    b.key.to_owned(),
                    rspc::HttpContextBinding {
                        header: b.header.clone(),
                        scheme: b.scheme.as_str(),
                        sensitive: b.sensitive,
                    },
                )
            })
            .collect()
    }

    fn extract_pairs<'a>(
        &self,
        entries: &[ContextEntry],
        headers: &'a HeaderMap,
    ) -> Result<Vec<(&'static str, &'a str)>, PrepareRejection> {
        let lookup = HeaderMapLookup(headers);
        let mut pairs = Vec::with_capacity(entries.len());
        for entry in entries {
            let key = entry.spec.key;
            let Some(binding) = self.binding(key) else {
                return Err(self.prepare_error_response(PrepareError::Internal(
                    "call context key missing from HttpMapping",
                )));
            };
            match lookup.get(&binding.header) {
                HeaderLookupResult::Missing => {}
                HeaderLookupResult::Duplicate => {
                    return Err(self.prepare_error_response(PrepareError::bad_context(
                        Some(key),
                        ContextErrorReason::Duplicate,
                        format!("duplicate context '{key}'"),
                    )));
                }
                HeaderLookupResult::InvalidBytes => {
                    return Err(self.prepare_error_response(PrepareError::bad_context(
                        Some(key),
                        ContextErrorReason::Invalid,
                        format!("invalid context '{key}': header must be valid UTF-8"),
                    )));
                }
                HeaderLookupResult::Single(raw) => {
                    let value = if binding.scheme == HttpScheme::Bearer {
                        let Some(token) = strip_bearer_prefix(raw) else {
                            return Err(self.prepare_error_response(PrepareError::bad_context(
                                Some(key),
                                ContextErrorReason::Invalid,
                                "expected Bearer token",
                            )));
                        };
                        token
                    } else {
                        raw
                    };
                    pairs.push((key, value));
                }
            }
        }
        Ok(pairs)
    }

    fn prepare_error_response(&self, err: PrepareError) -> PrepareRejection {
        let mut frame = Frame::from_prepare_error(err, |key, reason| self.status_for(key, reason));
        let log_error = frame.log_error.take();
        (frame_response(frame), log_error)
    }
}

/// Replace an oversized context rejection with `500 Internal` (`PROTOCOL.md` LIM-02).
pub fn clamp_prepare_rejection(
    (mut response, mut log_error): PrepareRejection,
    limit: Option<usize>,
) -> PrepareRejection {
    if let Some(limit) = limit
        && response.body().len() > limit
    {
        log_error = Some(format!(
            "context error response ({} bytes) exceeded response limit ({limit} bytes)",
            response.body().len()
        ));
        response = crate::internal_error_response();
    }
    (response, log_error)
}

/// Bound [`Procedures`] paired with its validated [`HttpMapping`], ready to mount on an HTTP
/// integration endpoint (such as `rspc_axum::Endpoint::new`).
#[derive(Clone)]
pub struct HttpRoutes<TCtx> {
    procedures: Procedures<TCtx>,
    mapping: HttpMapping,
}

impl<TCtx> fmt::Debug for HttpRoutes<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRoutes")
            .field("mapping", &self.mapping)
            .finish_non_exhaustive()
    }
}

impl<TCtx> HttpRoutes<TCtx> {
    /// Borrow the underlying runnable [`Procedures`].
    pub fn procedures(&self) -> &Procedures<TCtx> {
        &self.procedures
    }

    /// Borrow the validated [`HttpMapping`].
    pub fn mapping(&self) -> &HttpMapping {
        &self.mapping
    }

    /// Decompose into runnable [`Procedures`] and [`HttpMapping`].
    pub fn into_parts(self) -> (Procedures<TCtx>, HttpMapping) {
        (self.procedures, self.mapping)
    }

    /// Return the CORS `Access-Control-Allow-Headers` allow-list for these routes.
    pub fn request_headers(&self) -> Vec<HeaderName> {
        self.mapping.request_headers()
    }

    /// Pair this mapping with `types` for OpenAPI or TypeScript export.
    #[cfg(feature = "router")]
    #[cfg_attr(docsrs, doc(cfg(feature = "router")))]
    pub fn contract<'a>(&'a self, types: &'a rspc::Types) -> HttpContract<'a> {
        HttpContract {
            types,
            mapping: &self.mapping,
        }
    }
}

impl<TCtx> From<Procedures<TCtx>> for HttpRoutes<TCtx> {
    /// Wrap [`Procedures`] using default HTTP context resolution.
    ///
    /// Succeeds for routers with no context or only non-sensitive (`SENSITIVE = false`) context.
    ///
    /// # Panics
    ///
    /// Panics if any procedure declares a `SENSITIVE = true` [`CallContext`] without an explicit
    /// [`HttpContext`] binding.
    #[allow(clippy::panic)]
    fn from(procedures: Procedures<TCtx>) -> Self {
        match HttpContext::new().bind(procedures) {
            Ok(routes) => routes,
            Err(err) => panic!("{err}"),
        }
    }
}

impl<TCtx> From<&Procedures<TCtx>> for HttpRoutes<TCtx> {
    fn from(procedures: &Procedures<TCtx>) -> Self {
        Self::from(procedures.clone())
    }
}

/// A compiled [`rspc::RouterPlan`] paired with its validated [`HttpMapping`], ready to export
/// TypeScript/OpenAPI contracts or bind into runnable [`HttpRoutes`].
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
#[must_use]
pub struct HttpPlan<TCtx = ()> {
    plan: rspc::RouterPlan<TCtx>,
    mapping: HttpMapping,
}

#[cfg(feature = "router")]
impl<TCtx> fmt::Debug for HttpPlan<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpPlan")
            .field("plan", &self.plan)
            .field("mapping", &self.mapping)
            .finish()
    }
}

#[cfg(feature = "router")]
impl<TCtx> HttpPlan<TCtx> {
    /// Borrow the combined HTTP contract for OpenAPI or TypeScript export.
    pub fn contract(&self) -> HttpContract<'_> {
        HttpContract {
            types: self.plan.contract(),
            mapping: &self.mapping,
        }
    }

    /// Borrow the validated [`HttpMapping`].
    pub fn mapping(&self) -> &HttpMapping {
        &self.mapping
    }

    /// Return the CORS `Access-Control-Allow-Headers` allow-list for this plan.
    pub fn request_headers(&self) -> Vec<HeaderName> {
        self.mapping.request_headers()
    }

    /// Consume the plan, run router/procedure setup hooks once, and return bound [`HttpRoutes`]
    /// and [`rspc::Types`].
    pub fn bind(self) -> (HttpRoutes<TCtx>, rspc::Types)
    where
        TCtx: 'static,
    {
        let (procedures, types) = self.plan.bind();
        (
            HttpRoutes {
                procedures,
                mapping: self.mapping,
            },
            types,
        )
    }

    /// Like [`Self::bind`], supplying initial [`rspc::State`].
    pub fn bind_with_state(self, state: rspc::State) -> (HttpRoutes<TCtx>, rspc::Types)
    where
        TCtx: 'static,
    {
        let (procedures, types) = self.plan.bind_with_state(state);
        (
            HttpRoutes {
                procedures,
                mapping: self.mapping,
            },
            types,
        )
    }

    /// Export TypeScript bindings with resolved HTTP context metadata (`http` and `bearer`).
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_typescript(
        &self,
        exporter: &rspc::Typescript,
    ) -> Result<String, specta_typescript::Error> {
        self.contract().export_typescript(exporter)
    }

    /// Export TypeScript bindings to `path` with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_typescript_to(
        &self,
        exporter: &rspc::Typescript,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), specta_typescript::Error> {
        self.contract().export_typescript_to(exporter, path)
    }

    /// Export an `OperationManifest` TypeScript file with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_manifest(
        &self,
        exporter: &rspc::Typescript,
    ) -> Result<String, specta_typescript::Error> {
        self.contract().export_manifest(exporter)
    }

    /// Export an `OperationManifest` TypeScript file to `path` with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_manifest_to(
        &self,
        exporter: &rspc::Typescript,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), specta_typescript::Error> {
        self.contract().export_manifest_to(exporter, path)
    }
}

/// Borrowed pairing of compiled [`rspc::Types`] and its validated [`HttpMapping`], used by
/// OpenAPI and TypeScript exporters.
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
#[derive(Clone, Copy, Debug)]
pub struct HttpContract<'a> {
    types: &'a rspc::Types,
    mapping: &'a HttpMapping,
}

#[cfg(feature = "router")]
impl<'a> HttpContract<'a> {
    /// Pair compiled [`rspc::Types`] with an already-validated [`HttpMapping`].
    pub fn new(types: &'a rspc::Types, mapping: &'a HttpMapping) -> Self {
        Self { types, mapping }
    }

    /// Borrow the underlying [`rspc::Types`].
    pub fn types(&self) -> &'a rspc::Types {
        self.types
    }

    /// Borrow the validated [`HttpMapping`].
    pub fn mapping(&self) -> &'a HttpMapping {
        self.mapping
    }

    /// Canonical snapshot for `cargo rspc diff`, including HTTP bindings and file-route
    /// requirements. The operation hash remains transport-neutral.
    pub fn canonical_contract(&self) -> Result<String, rspc::FormatError> {
        let manifest = self.types.operation_manifest()?;
        Ok(manifest.canonical_contract_with_http_context(
            &self.mapping.context_bindings(),
            &self.mapping.0.route_requirements,
        ))
    }

    /// Digest (`"http-v1-<24 lowercase hex>"`) of how this plan serves the router over HTTP: the
    /// methods and context keys of every procedure, the header, scheme and sensitivity of every
    /// key, and the keys that only file routes use. Generated bindings carry it as `httpPlanHash`,
    /// next to the transport-neutral `contractHash`.
    pub fn http_plan_hash(&self) -> Result<String, rspc::FormatError> {
        let manifest = self.types.operation_manifest()?;
        Ok(manifest.http_plan_hash(&self.mapping.context_bindings()))
    }

    /// Return the CORS `Access-Control-Allow-Headers` allow-list for this contract.
    pub fn request_headers(&self) -> Vec<HeaderName> {
        self.mapping.request_headers()
    }

    /// Export TypeScript bindings with resolved HTTP context metadata (`http` and `bearer`).
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_typescript(
        &self,
        exporter: &rspc::Typescript,
    ) -> Result<String, specta_typescript::Error> {
        exporter
            .clone()
            .with_http_context(self.mapping.typescript_bindings())
            .export(self.types)
    }

    /// Export TypeScript bindings to `path` with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_typescript_to(
        &self,
        exporter: &rspc::Typescript,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), specta_typescript::Error> {
        exporter
            .clone()
            .with_http_context(self.mapping.typescript_bindings())
            .export_to(path, self.types)
    }

    /// Export an `OperationManifest` TypeScript file with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_manifest(
        &self,
        exporter: &rspc::Typescript,
    ) -> Result<String, specta_typescript::Error> {
        let manifest = self.types.operation_manifest().map_err(|err| {
            specta_typescript::Error::framework("unable to resolve Serde wire types", err)
        })?;
        exporter
            .clone()
            .with_http_context(self.mapping.typescript_bindings())
            .export_manifest(&manifest)
    }

    /// Export an `OperationManifest` TypeScript file to `path` with resolved HTTP context metadata.
    #[cfg(feature = "typescript")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typescript")))]
    pub fn export_manifest_to(
        &self,
        exporter: &rspc::Typescript,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), specta_typescript::Error> {
        let manifest = self.types.operation_manifest().map_err(|err| {
            specta_typescript::Error::framework("unable to resolve Serde wire types", err)
        })?;
        exporter
            .clone()
            .with_http_context(self.mapping.typescript_bindings())
            .export_manifest_to(path, &manifest)
    }
}
