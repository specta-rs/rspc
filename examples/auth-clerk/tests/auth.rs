//! The token verifier and the middleware chain, against a local JWKS server and without HTTP.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::{SystemTime, UNIX_EPOCH};

use example_auth_clerk::{
    auth::{ClerkAuthError, ClerkSessionToken, ClerkVerifier},
    router::{AppCtx, FeedResponse, OrgMembersResponse, Profile, http_plan},
};
use rspc::{TestCaller, TestError};
use serde_json::{Value, json};

#[path = "../../auth-test/jwks.rs"]
mod jwks;

const ISSUER: &str = "https://local.clerk.accounts.dev";
const ORIGIN: &str = "http://localhost:3000";
const JWKS: &str = "/.well-known/jwks.json";

fn claims(changes: Value) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({
        "iss": ISSUER, "sub": "user_1", "sid": "sess_1", "azp": ORIGIN,
        "exp": now + 600, "nbf": now - 10,
    });
    for (key, value) in changes.as_object().unwrap() {
        claims[key] = value.clone();
    }
    claims
}

fn caller() -> TestCaller<AppCtx> {
    TestCaller::from_procedures(http_plan().bind().0.into_parts().0)
}

fn ctx(verifier: &ClerkVerifier) -> AppCtx {
    AppCtx {
        verifier: verifier.clone(),
        bios: Default::default(),
    }
}

/// The middleware error of `me.profile` for one token.
async fn denied(verifier: &ClerkVerifier, token: &str) -> (u16, ClerkAuthError) {
    let result = caller()
        .with_context::<ClerkSessionToken>(token)
        .query_by_key::<_, Profile, Value>(ctx(verifier), "me.profile", &())
        .await;
    match result {
        Err(TestError::Middleware { status, error }) => {
            (status, serde_json::from_value(error).unwrap())
        }
        other => panic!("expected a middleware error, got {other:?}"),
    }
}

#[tokio::test]
async fn verifies_sessions_and_builds_each_context_from_them() {
    let (addr, key, rotated, rogue) = jwks::start(JWKS, "key-1", "key-2").await;
    let base = format!("http://{addr}");
    let verifier = ClerkVerifier::new(format!("{base}{JWKS}"), ISSUER, vec![ORIGIN.into()]);
    let as_user = |changes| caller().with_context::<ClerkSessionToken>(key.sign(&claims(changes)));

    // Both claim layouts of an organization mean the same.
    for org in [
        json!({"org_id": "org_1", "org_role": "org:admin"}),
        json!({"o": {"id": "org_1", "rol": "org:admin"}}),
    ] {
        let members: OrgMembersResponse = as_user(org)
            .query_by_key::<_, _, Value>(ctx(&verifier), "org.members", &())
            .await
            .unwrap();
        assert_eq!(members.org_id, "org_1");
        assert_eq!(members.role.as_deref(), Some("org:admin"));
    }
    // A session without one is signed in, but not into an organization.
    let outside = as_user(json!({}))
        .query_by_key::<_, OrgMembersResponse, Value>(ctx(&verifier), "org.members", &())
        .await;
    assert!(
        matches!(outside, Err(TestError::Middleware { status: 403, error })
            if error == json!({"code": "OrganizationRequired"}))
    );

    // Optional authentication: no token is anonymous, a bad token is an error.
    let feed = caller()
        .query_by_key::<_, FeedResponse, Value>(ctx(&verifier), "feed.list", &())
        .await
        .unwrap();
    assert_eq!(feed.viewer_id, None);
    let expired = as_user(json!({"exp": 1}))
        .query_by_key::<_, FeedResponse, Value>(ctx(&verifier), "feed.list", &())
        .await;
    assert!(matches!(
        expired,
        Err(TestError::Middleware { status: 401, .. })
    ));

    let invalid = (401, ClerkAuthError::InvalidToken);
    let party = (403, ClerkAuthError::UnauthorizedParty);
    let signed = |changes| key.sign(&claims(changes));
    for (token, expected) in [
        (signed(json!({"exp": 1})), (401, ClerkAuthError::Expired)),
        (signed(json!({"iss": "https://other"})), invalid.clone()),
        (
            signed(json!({"azp": "https://evil.example"})),
            party.clone(),
        ),
        (signed(json!({"azp": null})), party),
        // Same key ID, different key.
        (rogue.sign(&claims(json!({}))), invalid.clone()),
        // Not published yet.
        (rotated.sign(&claims(json!({}))), invalid.clone()),
        // `alg: none` and `alg: HS256` never reach a key.
        ("eyJhbGciOiJub25lIn0.e30.".into(), invalid.clone()),
        (
            "eyJhbGciOiJIUzI1NiIsImtpZCI6ImtleS0xIn0.e30.AA".into(),
            invalid.clone(),
        ),
        ("garbage".into(), invalid),
    ] {
        assert_eq!(denied(&verifier, &token).await, expected, "{token}");
    }

    // An unknown key ID refreshes the key set within its TTL.
    let client = reqwest::Client::new();
    client.post(format!("{base}/rotate")).send().await.unwrap();
    let profile: Profile = caller()
        .with_context::<ClerkSessionToken>(rotated.sign(&claims(json!({}))))
        .query_by_key::<_, _, Value>(ctx(&verifier), "me.profile", &())
        .await
        .unwrap();
    assert_eq!(profile.user.user_id, "user_1");

    // If the keys cannot be fetched, the client learns nothing about why.
    let unreachable = ClerkVerifier::new(format!("{base}/missing"), ISSUER, vec![]);
    let result = as_user(json!({}))
        .query_by_key::<_, Profile, Value>(ctx(&unreachable), "me.profile", &())
        .await;
    assert!(matches!(result, Err(TestError::Internal(_))), "{result:?}");
}

#[test]
fn tokens_never_reach_debug_output_and_bindings_are_current() {
    assert!(!format!("{:?}", ClerkSessionToken("secret".into())).contains("secret"));
    let bindings = http_plan()
        .export_typescript(&rspc::Typescript::default())
        .unwrap();
    assert_eq!(bindings, include_str!("../web/src/bindings.ts"));
}
