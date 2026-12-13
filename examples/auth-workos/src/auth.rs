use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use jsonwebtoken::{
    decode, decode_header,
    errors::ErrorKind,
    jwk::{Jwk, JwkSet},
    Algorithm, DecodingKey, Validation,
};
use rspc::{
    middleware::Layer, ContextHeader, ContextHeaderError, Error, ProcedureError, ResolverError,
};
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::sync::{Mutex, RwLock};

use crate::router::{AppCtx, AuthedCtx, OptionalAuthedCtx, OrgScopedCtx};

/// WorkOS AuthKit access token extracted from `authorization: Bearer <jwt>` before `ctx_fn` runs.
#[derive(Clone)]
pub struct WorkOsAccessToken(pub String);

impl fmt::Debug for WorkOsAccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkOsAccessToken(\"[REDACTED]\")")
    }
}

impl ContextHeader for WorkOsAccessToken {
    const KEY: &'static str = "workosAuth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        let token = raw
            .strip_prefix("Bearer ")
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                ContextHeaderError::unauthorized("authorization header must be a Bearer token")
            })?;
        Ok(Self(token.to_string()))
    }
}

/// Active WorkOS Organization ID sent in `x-organization-id` alongside the access token.
///
/// Pairing this with `WorkOsAccessToken` demonstrates multi-key `ContextHeader` and lets
/// TanStack Query scope workspace caches cleanly via `contextHeader("organization", orgId)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkOsOrgHeader(pub String);

impl ContextHeader for WorkOsOrgHeader {
    const KEY: &'static str = "organization";
    const HEADER: &'static str = "x-organization-id";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        if raw.starts_with("org_") && raw.len() > 4 {
            Ok(Self(raw.to_string()))
        } else {
            Err(ContextHeaderError::bad_request(
                "x-organization-id must start with org_",
            ))
        }
    }
}

/// Verified WorkOS AuthKit session identity extracted from an AuthKit access token JWT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct WorkOsIdentity {
    pub user_id: String,
    pub session_id: String,
    pub org_id: Option<String>,
    pub role: Option<String>,
    pub permissions: Vec<String>,
}

/// Typed middleware errors emitted on the `middleware_error` wire envelope
/// (`RspcMiddlewareError<WorkOsAuthError>` in TypeScript).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code", content = "detail")]
pub enum WorkOsAuthError {
    Expired,
    InvalidToken,
    MissingPermission {
        permission: String,
    },
    OrganizationMismatch,
    /// Returned with status 503 internally; `rspc-http` maps `>= 500` middleware statuses
    /// to `500 Internal` so infrastructure failures never leak details (`PROTOCOL.md` ENV-06).
    JwksUnavailable,
}

impl Error for WorkOsAuthError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        match self {
            Self::Expired | Self::InvalidToken => 401,
            Self::MissingPermission { .. } | Self::OrganizationMismatch => 403,
            Self::JwksUnavailable => 503,
        }
    }
}

/// Standard WorkOS AuthKit access token JWT claims.
#[derive(Debug, Deserialize)]
struct WorkOsClaims {
    sub: String,
    sid: String,
    org_id: Option<String>,
    role: Option<String>,
    #[serde(default)]
    permissions: Vec<String>,
}

struct CachedJwks {
    fetched_at: Instant,
    set: JwkSet,
}

/// Illustrative RS256 WorkOS AuthKit access token verifier against WorkOS's JWKS endpoint
/// (`https://api.workos.com/sso/jwks/{client_id}`) with TTL caching, explicit HTTP timeout,
/// and single-flight refresh on key rotation (`kid` miss).
#[derive(Clone)]
pub struct WorkOsVerifier {
    jwks_url: Arc<str>,
    issuer: Arc<str>,
    http: reqwest::Client,
    cache: Arc<RwLock<Option<CachedJwks>>>,
    refresh_lock: Arc<Mutex<()>>,
    cache_ttl: Duration,
}

impl WorkOsVerifier {
    /// Construct a verifier using WorkOS AuthKit's standard JWKS and issuer URLs for `client_id`.
    pub fn for_client_id(client_id: &str) -> Self {
        Self::new(
            format!("https://api.workos.com/sso/jwks/{client_id}"),
            format!("https://api.workos.com/user_management/{client_id}"),
        )
    }

    pub fn new(jwks_url: impl Into<String>, issuer: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            jwks_url: Arc::from(jwks_url.into()),
            issuer: Arc::from(issuer.into()),
            http,
            cache: Arc::new(RwLock::new(None)),
            refresh_lock: Arc::new(Mutex::new(())),
            cache_ttl: Duration::from_secs(300),
        }
    }

    pub async fn verify(&self, raw_jwt: &str) -> Result<WorkOsIdentity, WorkOsAuthError> {
        let header = decode_header(raw_jwt).map_err(|_| WorkOsAuthError::InvalidToken)?;
        if header.alg != Algorithm::RS256 {
            return Err(WorkOsAuthError::InvalidToken);
        }
        let kid = header.kid.ok_or(WorkOsAuthError::InvalidToken)?;
        let jwk = self.lookup_jwk(&kid).await?;
        let decoding_key =
            DecodingKey::from_jwk(&jwk).map_err(|_| WorkOsAuthError::InvalidToken)?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[self.issuer.as_ref()]);
        validation.validate_exp = true;
        validation.validate_aud = false;

        let token_data =
            decode::<WorkOsClaims>(raw_jwt, &decoding_key, &validation).map_err(|err| match err
                .kind()
            {
                ErrorKind::ExpiredSignature => WorkOsAuthError::Expired,
                _ => WorkOsAuthError::InvalidToken,
            })?;

        let claims = token_data.claims;
        Ok(WorkOsIdentity {
            user_id: claims.sub,
            session_id: claims.sid,
            org_id: claims.org_id,
            role: claims.role,
            permissions: claims.permissions,
        })
    }

    async fn lookup_jwk(&self, kid: &str) -> Result<Jwk, WorkOsAuthError> {
        let cached_key = |cache: Option<&CachedJwks>| {
            cache
                .filter(|cached| cached.fetched_at.elapsed() < self.cache_ttl)
                .and_then(|cached| cached.set.find(kid))
                .cloned()
        };
        if let Some(key) = cached_key(self.cache.read().await.as_ref()) {
            return Ok(key);
        }

        // Recheck after acquiring the refresh lock in case another caller fetched this key.
        let _refresh_guard = self.refresh_lock.lock().await;
        if let Some(key) = cached_key(self.cache.read().await.as_ref()) {
            return Ok(key);
        }

        let fresh_set: JwkSet = self
            .http
            .get(self.jwks_url.as_ref())
            .send()
            .await
            .map_err(|_| WorkOsAuthError::JwksUnavailable)?
            .error_for_status()
            .map_err(|_| WorkOsAuthError::JwksUnavailable)?
            .json()
            .await
            .map_err(|_| WorkOsAuthError::JwksUnavailable)?;

        let found = fresh_set.find(kid).cloned();
        *self.cache.write().await = Some(CachedJwks {
            fetched_at: Instant::now(),
            set: fresh_set,
        });

        found.ok_or(WorkOsAuthError::InvalidToken)
    }
}

/// Requires a verified WorkOS AuthKit access token (`String -> WorkOsIdentity`).
pub fn require_workos_auth() -> Layer<AppCtx, AuthedCtx, WorkOsAccessToken, WorkOsAuthError> {
    Layer::map(|ctx: AppCtx, token: WorkOsAccessToken| async move {
        let identity = ctx.verifier.verify(&token.0).await?;
        Ok(AuthedCtx {
            identity,
            projects: ctx.projects,
        })
    })
}

/// Accepts an optional WorkOS AuthKit access token.
pub fn optional_workos_auth(
) -> Layer<AppCtx, OptionalAuthedCtx, Option<WorkOsAccessToken>, WorkOsAuthError> {
    Layer::map(|ctx: AppCtx, token: Option<WorkOsAccessToken>| async move {
        let identity = match token {
            Some(tok) => Some(ctx.verifier.verify(&tok.0).await?),
            None => None,
        };
        Ok(OptionalAuthedCtx { identity })
    })
}

/// Composable WorkOS RBAC layer enforcing a fine-grained permission from the JWT `permissions` claim.
pub fn require_permission(
    permission: &'static str,
) -> Layer<AuthedCtx, AuthedCtx, (), WorkOsAuthError> {
    Layer::map(move |ctx: AuthedCtx, ()| async move {
        if ctx.identity.permissions.iter().any(|p| p == permission) {
            Ok(ctx)
        } else {
            Err(WorkOsAuthError::MissingPermission {
                permission: permission.to_string(),
            })
        }
    })
}

/// Composable organization-scoping layer enforcing that the `x-organization-id` header
/// matches the verified WorkOS access token's `org_id` claim.
pub fn require_org_match() -> Layer<AuthedCtx, OrgScopedCtx, WorkOsOrgHeader, WorkOsAuthError> {
    Layer::map(|ctx: AuthedCtx, header: WorkOsOrgHeader| async move {
        if ctx.identity.org_id.as_deref() != Some(header.0.as_str()) {
            return Err(WorkOsAuthError::OrganizationMismatch);
        }
        Ok(OrgScopedCtx {
            identity: ctx.identity,
            org_id: header.0,
            projects: ctx.projects,
        })
    })
}
