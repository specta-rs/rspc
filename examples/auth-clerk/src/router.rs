use std::{
    collections::HashMap,
    convert::Infallible,
    path::Path,
    sync::{Arc, RwLock},
};

use futures_util::stream;
use rspc::{Error, Procedure, ProcedureError, ProcedureExt, ResolverError, Router, Types};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::auth::{
    optional_clerk_auth, require_clerk_auth, require_clerk_org, ClerkUser, ClerkVerifier,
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

fn profile() -> rspc::Query<AppCtx, (), Profile, AppError> {
    Procedure::builder::<AppError>()
        .with(require_clerk_auth())
        .query(|ctx: AuthedCtx, _: ()| async move {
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
        })
}

pub fn build_router() -> Router<AppCtx> {
    let public = Router::<AppCtx>::new().procedure(
        "health",
        Procedure::builder::<Infallible>().query(|_ctx: AppCtx, _: ()| async move { Ok("ok") }),
    );

    let feed = Router::<AppCtx>::new().procedure(
        "list",
        Procedure::builder::<Infallible>()
            .with(optional_clerk_auth())
            .query(|ctx: OptionalAuthedCtx, _: ()| async move {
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
            }),
    );

    let me = Router::<AppCtx>::new()
        .single_flight(true)
        .register("profile", profile)
        .procedure(
            "updateBio",
            Procedure::builder::<AppError>()
                .with(require_clerk_auth())
                .mutation_with_invalidation(|ctx: AuthedCtx, bio: String, changes| async move {
                    const MAX_LEN: usize = 160;
                    if bio.len() > MAX_LEN {
                        return Err(AppError::BioTooLong {
                            max: MAX_LEN as u32,
                        });
                    }
                    changes
                        .invalidate(profile.at(()))
                        .expect("profile is registered and unit always serializes");
                    if let Ok(mut map) = ctx.bios.write() {
                        map.insert(ctx.user.user_id.clone(), bio.clone());
                    }
                    Ok(Profile {
                        user: ctx.user,
                        bio,
                    })
                }),
        )
        .procedure(
            "notifications",
            Procedure::builder::<AppError>()
                .with(require_clerk_auth())
                .subscription(|ctx: AuthedCtx, count: u32| async move {
                    let user_id = ctx.user.user_id;
                    Ok(stream::iter((0..count).map(move |i| {
                        Ok::<_, AppError>(format!("notification-{i}-for-{user_id}"))
                    })))
                }),
        );

    let org = Router::<AppCtx>::new().procedure(
        "members",
        Procedure::builder::<AppError>()
            .with(require_clerk_auth())
            .with(require_clerk_org())
            .query(|ctx: OrgAuthedCtx, _: ()| async move {
                Ok(OrgMembersResponse {
                    org_id: ctx.org_id.clone(),
                    requested_by: ctx.user.user_id.clone(),
                    role: ctx.user.org_role.clone(),
                    members: vec![ctx.user.user_id, format!("teammate@{}", ctx.org_id)],
                })
            }),
    );

    Router::<AppCtx>::new()
        .nest("public", public)
        .nest("feed", feed)
        .nest("me", me)
        .nest("org", org)
}

pub fn export_bindings(path: impl AsRef<Path>, types: &Types) -> Result<(), String> {
    rspc::Typescript::default()
        .export_to(path, types)
        .map_err(|err| err.to_string())
}
