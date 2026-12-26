use std::{
    collections::HashMap,
    convert::Infallible,
    path::Path,
    sync::{Arc, RwLock},
};

use futures_util::stream;
use rspc::{Error, Procedure, ProcedureError, ResolverError, Router};
use rspc_http::{HttpContext, HttpPlan};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::auth::{
    WorkOsAccessToken, WorkOsIdentity, WorkOsOrg, WorkOsVerifier, optional_workos_auth,
    require_org_match, require_permission, require_workos_auth,
};

#[derive(Clone)]
pub struct AppCtx {
    pub verifier: WorkOsVerifier,
    pub projects: Arc<RwLock<HashMap<String, Vec<Project>>>>,
}

#[derive(Clone)]
pub struct AuthedCtx {
    pub identity: WorkOsIdentity,
    pub projects: Arc<RwLock<HashMap<String, Vec<Project>>>>,
}

#[derive(Clone)]
pub struct OptionalAuthedCtx {
    pub identity: Option<WorkOsIdentity>,
}

#[derive(Clone)]
pub struct OrgScopedCtx {
    pub identity: WorkOsIdentity,
    pub org_id: String,
    pub projects: Arc<RwLock<HashMap<String, Vec<Project>>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "code", content = "detail")]
pub enum AppError {
    EmptyProjectName,
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Project {
    pub id: String,
    pub org_id: String,
    pub name: String,
    pub created_by: String,
}

#[derive(Clone, Debug, Deserialize, Type)]
pub struct CreateProjectInput {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct CatalogResponse {
    pub viewer_id: Option<String>,
    pub tier: String,
}

pub fn build_router() -> Router<AppCtx> {
    let public = Router::<AppCtx>::new().procedure(
        "status",
        Procedure::builder::<Infallible>().query(|_ctx: AppCtx, _: ()| async move { Ok("ok") }),
    );

    let catalog = Router::<AppCtx>::new().procedure(
        "list",
        Procedure::builder::<Infallible>()
            .with(optional_workos_auth())
            .query(|ctx: OptionalAuthedCtx, _: ()| async move {
                match ctx.identity {
                    Some(id) => Ok(CatalogResponse {
                        viewer_id: Some(id.user_id),
                        tier: id.role.unwrap_or_else(|| "member".to_string()),
                    }),
                    None => Ok(CatalogResponse {
                        viewer_id: None,
                        tier: "anonymous".to_string(),
                    }),
                }
            }),
    );

    let me = Router::<AppCtx>::new().procedure(
        "session",
        Procedure::builder::<Infallible>()
            .with(require_workos_auth())
            .query(|ctx: AuthedCtx, _: ()| async move { Ok(ctx.identity) }),
    );

    let projects = Router::<AppCtx>::new()
        .procedure(
            "list",
            Procedure::builder::<AppError>()
                .with(require_workos_auth())
                .with(require_org_match())
                .query(|ctx: OrgScopedCtx, _: ()| async move {
                    let list = ctx
                        .projects
                        .read()
                        .ok()
                        .and_then(|map| map.get(&ctx.org_id).cloned())
                        .unwrap_or_default();
                    Ok(list)
                }),
        )
        .procedure(
            "create",
            Procedure::builder::<AppError>()
                .with(require_workos_auth())
                .with(require_permission("projects:write"))
                .with(require_org_match())
                .mutation(|ctx: OrgScopedCtx, input: CreateProjectInput| async move {
                    let trimmed = input.name.trim();
                    if trimmed.is_empty() {
                        return Err(AppError::EmptyProjectName);
                    }
                    let mut map = ctx.projects.write().expect("projects lock");
                    let entries = map.entry(ctx.org_id.clone()).or_default();
                    let project = Project {
                        id: format!("proj_{}", entries.len() + 1),
                        org_id: ctx.org_id,
                        name: trimmed.to_string(),
                        created_by: ctx.identity.user_id,
                    };
                    entries.push(project.clone());
                    Ok(project)
                }),
        )
        .procedure(
            "events",
            Procedure::builder::<AppError>()
                .with(require_workos_auth())
                .with(require_org_match())
                .subscription(|ctx: OrgScopedCtx, count: u32| async move {
                    let org_id = ctx.org_id;
                    let user_id = ctx.identity.user_id;
                    Ok(stream::iter((0..count).map(move |i| {
                        Ok::<_, AppError>(format!("{org_id}:{user_id}:event-{i}"))
                    })))
                }),
        );

    Router::<AppCtx>::new()
        .nest("public", public)
        .nest("catalog", catalog)
        .nest("me", me)
        .nest("projects", projects)
}

/// The router and how its call context travels over HTTP. Endpoint, CORS and TypeScript all
/// derive from this one plan.
pub fn http_plan() -> HttpPlan<AppCtx> {
    let router = build_router().compile().expect("valid WorkOS router");
    HttpContext::new()
        .bearer::<WorkOsAccessToken>()
        .header::<WorkOsOrg>("x-organization-id")
        .compile(router)
        .expect("valid HTTP context")
}

pub fn export_bindings(path: impl AsRef<Path>, plan: &HttpPlan<AppCtx>) -> Result<(), String> {
    plan.export_typescript_to(&rspc::Typescript::default(), path)
        .map_err(|err| err.to_string())
}
