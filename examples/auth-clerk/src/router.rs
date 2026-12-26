use std::{
    collections::HashMap,
    convert::Infallible,
    path::Path,
    sync::{Arc, RwLock},
};

use futures_util::stream;
use rspc::{Error, ProcedureError, ResolverError, Router, Tag, mutation, query};
use rspc_http::{HttpContext, HttpPlan};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::auth::{
    ClerkSessionToken, ClerkUser, ClerkVerifier, optional_clerk_auth, require_clerk_auth,
    require_clerk_org,
};

#[derive(Clone)]
pub struct AppCtx {
    pub verifier: ClerkVerifier,
    pub bios: Arc<RwLock<HashMap<String, String>>>,
}

#[derive(Clone)]
pub struct AuthedCtx {
    pub user: ClerkUser,
    pub bios: Arc<RwLock<HashMap<String, String>>>,
}

#[derive(Clone)]
pub struct OptionalAuthedCtx {
    pub user: Option<ClerkUser>,
}

#[derive(Clone)]
pub struct OrgAuthedCtx {
    pub user: ClerkUser,
    pub org_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code", content = "detail")]
pub enum AppError {
    BioTooLong { max: u32 },
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct Profile {
    pub user: ClerkUser,
    pub bio: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct FeedResponse {
    pub viewer_id: Option<String>,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct OrgMembersResponse {
    pub org_id: String,
    pub requested_by: String,
    pub role: Option<String>,
    pub members: Vec<String>,
}

fn authed() -> Router<AppCtx, AuthedCtx> {
    Router::new().then(require_clerk_auth)
}

fn organization() -> Router<AppCtx, OrgAuthedCtx> {
    authed().then(require_clerk_org)
}

async fn profile(ctx: AuthedCtx) -> Result<Profile, AppError> {
    let bio = ctx
        .bios
        .read()
        .ok()
        .and_then(|map| map.get(&ctx.user.user_id).cloned())
        .unwrap_or_else(|| "No bio yet".to_string());
    Ok(Profile {
        user: ctx.user,
        bio,
    })
}

#[derive(Tag)]
enum ClerkTag {
    Profile,
}

async fn update_bio(ctx: AuthedCtx, bio: String) -> Result<Profile, AppError> {
    const MAX_LEN: usize = 160;
    if bio.len() > MAX_LEN {
        return Err(AppError::BioTooLong {
            max: MAX_LEN as u32,
        });
    }
    if let Ok(mut map) = ctx.bios.write() {
        map.insert(ctx.user.user_id.clone(), bio.clone());
    }
    Ok(Profile {
        user: ctx.user,
        bio,
    })
}

async fn notifications(
    ctx: AuthedCtx,
    count: u32,
) -> Result<impl futures_util::Stream<Item = Result<String, AppError>>, AppError> {
    let user_id = ctx.user.user_id;
    Ok(stream::iter((0..count).map(move |i| {
        Ok::<_, AppError>(format!("notification-{i}-for-{user_id}"))
    })))
}

async fn members(ctx: OrgAuthedCtx) -> Result<OrgMembersResponse, AppError> {
    Ok(OrgMembersResponse {
        org_id: ctx.org_id.clone(),
        requested_by: ctx.user.user_id.clone(),
        role: ctx.user.org_role.clone(),
        members: vec![ctx.user.user_id, format!("teammate@{}", ctx.org_id)],
    })
}

async fn feed(ctx: OptionalAuthedCtx) -> Result<FeedResponse, Infallible> {
    match ctx.user {
        Some(user) => Ok(FeedResponse {
            viewer_id: Some(user.user_id.clone()),
            items: vec![
                format!("Welcome back, {}", user.user_id),
                "Pinned announcement".to_string(),
            ],
        }),
        None => Ok(FeedResponse {
            viewer_id: None,
            items: vec!["Public announcement".to_string()],
        }),
    }
}

pub fn build_router() -> Router<AppCtx> {
    let public = Router::new().query("health", |_: AppCtx| async { Ok::<_, Infallible>("ok") });
    let me = authed()
        .procedure("profile", query(profile).reads([ClerkTag::Profile]))
        .procedure(
            "updateBio",
            mutation(update_bio).writes([ClerkTag::Profile]),
        )
        .subscription("notifications", notifications)
        .single_flight(true);

    Router::new()
        .nest("public", public)
        .nest(
            "feed",
            Router::new().then(optional_clerk_auth).query("list", feed),
        )
        .nest("me", me)
        .nest("org", organization().query("members", members))
}

/// The router and how its call context travels over HTTP. Endpoint, CORS and TypeScript all
/// derive from this one plan.
pub fn http_plan() -> HttpPlan<AppCtx> {
    let router = build_router().compile().expect("valid Clerk router");
    HttpContext::new()
        .bearer::<ClerkSessionToken>()
        .compile(router)
        .expect("valid HTTP context")
}

pub fn export_bindings(path: impl AsRef<Path>, plan: &HttpPlan<AppCtx>) -> Result<(), String> {
    plan.export_typescript_to(&rspc::Typescript::default(), path)
        .map_err(|err| err.to_string())
}
