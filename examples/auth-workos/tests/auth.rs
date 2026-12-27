//! The token verifier, both context keys and the organization partition, without HTTP.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::{SystemTime, UNIX_EPOCH};

use example_auth_workos::{
    auth::{WorkOsAccessToken, WorkOsAuthError, WorkOsOrg, WorkOsVerifier},
    router::{AppCtx, CatalogResponse, Project, http_plan},
};
use rspc::{CallContext, TestCaller, TestError};
use serde_json::{Value, json};

#[path = "../../auth-test/jwks.rs"]
mod jwks;

const ISSUER: &str = "https://api.workos.com/user_management/client_1";
const JWKS: &str = "/sso/jwks/client_1";
const ALL: [&str; 2] = ["projects:read", "projects:write"];

fn claims(org: Option<&str>, permissions: &[&str], exp: Option<u64>) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    json!({
        "iss": ISSUER, "sub": "user_1", "sid": "session_1", "org_id": org,
        "role": "admin", "permissions": permissions, "exp": exp.unwrap_or(now + 600),
    })
}

fn denial<T: std::fmt::Debug>(result: Result<T, TestError<Value>>) -> (u16, WorkOsAuthError) {
    match result {
        Err(TestError::Middleware { status, error }) => {
            (status, serde_json::from_value(error).unwrap())
        }
        other => panic!("expected a middleware error, got {other:?}"),
    }
}

#[tokio::test]
async fn organization_and_permissions_come_from_the_token_and_partition_the_data() {
    let (addr, key, rotated, rogue) = jwks::start(JWKS, "key-1", "key-2").await;
    let ctx = AppCtx {
        verifier: WorkOsVerifier::new(format!("http://{addr}{JWKS}"), ISSUER),
        projects: Default::default(),
    };
    let caller = TestCaller::from_procedures(http_plan().bind().0.into_parts().0);
    let member = |org: &str, permissions: &[&str]| {
        caller
            .with_context::<WorkOsAccessToken>(key.sign(&claims(Some(org), permissions, None)))
            .with_context::<WorkOsOrg>(org)
    };
    let (acme, beta) = (member("org_ACME", &ALL), member("org_BETA", &ALL));
    let create = async |who: &TestCaller<AppCtx>, name: &str| {
        who.mutation_by_key::<_, Project, Value>(
            ctx.clone(),
            "projects.create",
            &json!({ "name": name }),
        )
        .await
    };
    let list = async |who: &TestCaller<AppCtx>| {
        who.query_by_key::<_, Vec<Project>, Value>(ctx.clone(), "projects.list", &())
            .await
    };

    let created = create(&acme, " Rocket ").await.unwrap();
    assert_eq!((&*created.name, &*created.org_id), ("Rocket", "org_ACME"));
    assert_eq!(list(&acme).await.unwrap(), [created]);
    // The same project ID means nothing in another organization.
    assert_eq!(list(&beta).await.unwrap(), []);
    let foreign: Option<Project> = beta
        .query_by_key::<_, _, Value>(ctx.clone(), "projects.get", &"proj_1")
        .await
        .unwrap();
    assert_eq!(foreign, None);

    // The header asks for an organization. Only the token grants it.
    let mismatch = (403, WorkOsAuthError::OrganizationMismatch);
    let forged = acme.with_context::<WorkOsOrg>("org_BETA");
    assert_eq!(denial(list(&forged).await), mismatch);
    let personal = acme.with_context::<WorkOsAccessToken>(key.sign(&claims(None, &ALL, None)));
    assert_eq!(denial(list(&personal).await), mismatch);

    let viewer = member("org_ACME", &["projects:read"]);
    assert_eq!(list(&viewer).await.unwrap().len(), 1);
    let permission = "projects:write".to_owned();
    assert_eq!(
        denial(create(&viewer, "Nope").await),
        (403, WorkOsAuthError::MissingPermission { permission })
    );
    assert!(matches!(
        create(&acme, " ").await,
        Err(TestError::Domain(error)) if error == json!({"code": "EmptyProjectName"})
    ));

    for (token, error) in [
        (
            key.sign(&claims(None, &[], Some(1))),
            WorkOsAuthError::Expired,
        ),
        (
            rogue.sign(&claims(None, &[], None)),
            WorkOsAuthError::InvalidToken,
        ),
        (
            rotated.sign(&claims(None, &[], None)),
            WorkOsAuthError::InvalidToken,
        ),
        ("garbage".into(), WorkOsAuthError::InvalidToken),
    ] {
        let result = caller
            .with_context::<WorkOsAccessToken>(token)
            .query_by_key::<_, Value, Value>(ctx.clone(), "me.session", &())
            .await;
        assert_eq!(denial(result), (401, error));
    }

    // An unknown key ID refreshes the key set after rotation.
    reqwest::Client::new()
        .post(format!("http://{addr}/rotate"))
        .send()
        .await
        .unwrap();
    let session: Value = caller
        .with_context::<WorkOsAccessToken>(rotated.sign(&claims(None, &[], None)))
        .query_by_key::<_, Value, Value>(ctx.clone(), "me.session", &())
        .await
        .unwrap();
    assert_eq!(session["user_id"], "user_1");

    let anonymous: CatalogResponse = caller
        .query_by_key::<_, _, Value>(ctx.clone(), "catalog.list", &())
        .await
        .unwrap();
    assert_eq!((anonymous.viewer_id, &*anonymous.tier), (None, "anonymous"));
}

#[test]
fn organization_ids_are_checked_before_any_middleware_and_bindings_are_current() {
    assert_eq!(WorkOsOrg::parse("org_1"), Ok(WorkOsOrg("org_1".into())));
    assert!(WorkOsOrg::parse("org_").is_err() && WorkOsOrg::parse("1").is_err());
    assert!(!format!("{:?}", WorkOsAccessToken("secret".into())).contains("secret"));
    let bindings = http_plan()
        .export_typescript(&rspc::Typescript::default())
        .unwrap();
    assert_eq!(bindings, include_str!("../web/src/bindings.ts"));
}
