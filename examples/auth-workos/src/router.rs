use std::{
    collections::HashMap,
    convert::Infallible,
    path::Path,
    sync::{Arc, RwLock},
};

use futures_util::stream;
use rspc::{
    Deps, Error, Freshness, FreshnessScope, Procedure, ProcedureError, ResolverError, Router, Tag,
    change_feed, mutation, query,
};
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

#[derive(Tag)]
enum ProjectTag {
    List,
    Id(String),
}

async fn list_projects(ctx: OrgScopedCtx) -> Result<Vec<Project>, AppError> {
    let projects = ctx.projects.read().expect("projects lock");
    Ok(projects.get(&ctx.org_id).cloned().unwrap_or_default())
}

async fn get_project(
    ctx: OrgScopedCtx,
    id: String,
    deps: Deps,
) -> Result<Option<Project>, AppError> {
    let projects = ctx.projects.read().expect("projects lock");
    let found = projects
        .get(&ctx.org_id)
        .and_then(|list| list.iter().find(|project| project.id == id));
    deps.read(ProjectTag::Id(id));
    Ok(found.cloned())
}

async fn create_project(
    ctx: OrgScopedCtx,
    input: CreateProjectInput,
    deps: Deps,
) -> Result<Project, AppError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(AppError::EmptyProjectName);
    }
    let mut projects = ctx.projects.write().expect("projects lock");
    let entries = projects.entry(ctx.org_id.clone()).or_default();
    let project = Project {
        id: format!("proj_{}", entries.len() + 1),
        org_id: ctx.org_id,
        name: name.to_string(),
        created_by: ctx.identity.user_id,
    };
    entries.push(project.clone());
    deps.write_all([ProjectTag::List, ProjectTag::Id(project.id.clone())]);
    Ok(project)
}

async fn project_events(
    ctx: OrgScopedCtx,
    count: u32,
) -> Result<impl futures_util::Stream<Item = Result<String, AppError>>, AppError> {
    let (org_id, user_id) = (ctx.org_id, ctx.identity.user_id);
    Ok(stream::iter(
        (0..count).map(move |i| Ok(format!("{org_id}:{user_id}:event-{i}"))),
    ))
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

    // Every route below runs for one verified organization, which is also its freshness partition:
    // a member of another organization can neither read these revisions nor hear about them.
    let projects = Router::new()
        .then(require_workos_auth)
        .then(require_org_match)
        .freshness_scope(|ctx: &OrgScopedCtx| {
            FreshnessScope::new(format!("org:{}", ctx.org_id)).ok()
        })
        .single_flight(true)
        .procedure("list", query(list_projects).reads([ProjectTag::List]))
        .query("get", get_project)
        .procedure(
            "create",
            mutation(create_project).with(require_permission("projects:write")),
        )
        .subscription("events", project_events)
        .procedure("changes", change_feed());

    Router::<AppCtx>::new()
        .freshness(Freshness::in_memory())
        // Nothing outside the organization changes, so it needs no partition.
        .freshness_scope(|_| None)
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
