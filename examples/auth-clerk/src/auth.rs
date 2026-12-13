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

use crate::router::{AppCtx, AuthedCtx, OptionalAuthedCtx, OrgAuthedCtx};

/// Clerk session JWT extracted from the `authorization: Bearer <jwt>` header
/// before `ctx_fn` executes (`PROTOCOL.md` ORD-01 step 6 / CTX-03).
#[derive(Clone)]
pub struct ClerkSessionToken(pub String);

impl fmt::Debug for ClerkSessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClerkSessionToken(\"[REDACTED]\")")
    }
}

impl ContextHeader for ClerkSessionToken {
    const KEY: &'static str = "clerkAuth";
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

/// Verified Clerk session identity extracted from a Clerk session JWT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ClerkUser {
    pub user_id: String,
    pub session_id: Option<String>,
    pub org_id: Option<String>,
    pub org_role: Option<String>,
    pub org_slug: Option<String>,
}

/// Typed middleware errors emitted on the `middleware_error` wire envelope
/// (`RspcMiddlewareError<ClerkAuthError>` in TypeScript).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code")]
pub enum ClerkAuthError {
    Expired,
    InvalidToken,
    UnauthorizedParty,
    OrganizationRequired,
    /// Returned with status 503 internally; `rspc-http` maps `>= 500` middleware statuses
    /// to `500 Internal` so infrastructure failures never leak details (`PROTOCOL.md` ENV-06).
    JwksUnavailable,
}

impl Error for ClerkAuthError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        match self {
            Self::Expired | Self::InvalidToken => 401,
            Self::UnauthorizedParty | Self::OrganizationRequired => 403,
            Self::JwksUnavailable => 503,
        }
    }
}

/// Clerk session JWT v2 compact organization object (`"o": { "id", "rol", "slg" }`).
#[derive(Debug, Deserialize)]
struct ClerkCompactOrg {
    id: String,
    rol: Option<String>,
    slg: Option<String>,
}

/// Standard Clerk session JWT claims (supporting both v1 `org_*` and v2 compact `o` fields).
#[derive(Debug, Deserialize)]
struct ClerkClaims {
    sub: String,
    sid: Option<String>,
    azp: Option<String>,
    org_id: Option<String>,
    org_role: Option<String>,
    org_slug: Option<String>,
    o: Option<ClerkCompactOrg>,
}

struct CachedJwks {
    fetched_at: Instant,
    set: JwkSet,
}

/// Illustrative RS256 Clerk session JWT verifier against Clerk's JWKS endpoint
/// (`https://<your-clerk-domain>/.well-known/jwks.json`) with TTL caching,
/// explicit HTTP timeout, and single-flight refresh on key rotation (`kid` miss).
#[derive(Clone)]
pub struct ClerkVerifier {
    jwks_url: Arc<str>,
    issuer: Arc<str>,
    authorized_parties: Arc<[String]>,
    http: reqwest::Client,
    cache: Arc<RwLock<Option<CachedJwks>>>,
    refresh_lock: Arc<Mutex<()>>,
    cache_ttl: Duration,
}

impl ClerkVerifier {
    pub fn new(
        jwks_url: impl Into<String>,
        issuer: impl Into<String>,
        authorized_parties: Vec<String>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            jwks_url: Arc::from(jwks_url.into()),
            issuer: Arc::from(issuer.into()),
            authorized_parties: Arc::from(authorized_parties),
            http,
            cache: Arc::new(RwLock::new(None)),
            refresh_lock: Arc::new(Mutex::new(())),
            cache_ttl: Duration::from_secs(300),
        }
    }

    pub async fn verify(&self, raw_jwt: &str) -> Result<ClerkUser, ClerkAuthError> {
        let header = decode_header(raw_jwt).map_err(|_| ClerkAuthError::InvalidToken)?;
        if header.alg != Algorithm::RS256 {
            return Err(ClerkAuthError::InvalidToken);
        }
        let kid = header.kid.ok_or(ClerkAuthError::InvalidToken)?;
        let jwk = self.lookup_jwk(&kid).await?;
        let decoding_key = DecodingKey::from_jwk(&jwk).map_err(|_| ClerkAuthError::InvalidToken)?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[self.issuer.as_ref()]);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        // Clerk session tokens identify callers via `azp` rather than `aud` by default.
        validation.validate_aud = false;

        let token_data =
            decode::<ClerkClaims>(raw_jwt, &decoding_key, &validation).map_err(|err| match err
                .kind()
            {
                ErrorKind::ExpiredSignature => ClerkAuthError::Expired,
                _ => ClerkAuthError::InvalidToken,
            })?;

        let claims = token_data.claims;
        if !self.authorized_parties.is_empty() {
            let allowed = claims
                .azp
                .as_deref()
                .is_some_and(|azp| self.authorized_parties.iter().any(|p| p == azp));
            if !allowed {
                return Err(ClerkAuthError::UnauthorizedParty);
            }
        }

        let (org_id, org_role, org_slug) = match claims.o {
            Some(compact) => (Some(compact.id), compact.rol, compact.slg),
            None => (claims.org_id, claims.org_role, claims.org_slug),
        };

        Ok(ClerkUser {
            user_id: claims.sub,
            session_id: claims.sid,
            org_id,
            org_role,
            org_slug,
        })
    }

    async fn lookup_jwk(&self, kid: &str) -> Result<Jwk, ClerkAuthError> {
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
            .map_err(|_| ClerkAuthError::JwksUnavailable)?
            .error_for_status()
            .map_err(|_| ClerkAuthError::JwksUnavailable)?
            .json()
            .await
            .map_err(|_| ClerkAuthError::JwksUnavailable)?;

        let found = fresh_set.find(kid).cloned();
        *self.cache.write().await = Some(CachedJwks {
            fetched_at: Instant::now(),
            set: fresh_set,
        });

        found.ok_or(ClerkAuthError::InvalidToken)
    }
}

/// Requires a verified Clerk session JWT (`String -> ClerkUser`).
/// Reusable across any query, mutation, or subscription regardless of its domain error `TError`.
pub fn require_clerk_auth() -> Layer<AppCtx, AuthedCtx, ClerkSessionToken, ClerkAuthError> {
    Layer::map(|ctx: AppCtx, token: ClerkSessionToken| async move {
        let user = ctx.verifier.verify(&token.0).await?;
        Ok(AuthedCtx {
            user,
            bios: ctx.bios,
        })
    })
}

/// Accepts an optional Clerk session JWT:
/// - Absent `authorization` header -> `user: None`
/// - Malformed `authorization` header -> `401 ContextHeader`
/// - Present but expired/invalid JWT -> `401 ClerkAuthError`
pub fn optional_clerk_auth(
) -> Layer<AppCtx, OptionalAuthedCtx, Option<ClerkSessionToken>, ClerkAuthError> {
    Layer::map(|ctx: AppCtx, token: Option<ClerkSessionToken>| async move {
        let user = match token {
            Some(tok) => Some(ctx.verifier.verify(&tok.0).await?),
            None => None,
        };
        Ok(OptionalAuthedCtx { user })
    })
}

/// Composable second layer requiring an active Clerk Organization on the verified session.
pub fn require_clerk_org() -> Layer<AuthedCtx, OrgAuthedCtx, (), ClerkAuthError> {
    Layer::map(|ctx: AuthedCtx, ()| async move {
        let org_id = ctx
            .user
            .org_id
            .clone()
            .ok_or(ClerkAuthError::OrganizationRequired)?;
        Ok(OrgAuthedCtx {
            user: ctx.user,
            org_id,
        })
    })
}
