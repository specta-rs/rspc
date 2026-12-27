//! `contractHash` says what a router speaks, `httpPlanHash` how one HTTP plan carries it.
#![cfg(feature = "typescript")]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use rspc::{CallContext, Router, RouterPlan};
use rspc_http::HttpContext;

macro_rules! key {
    ($name:ident, $key:literal, $sensitive:literal) => {
        struct $name;
        impl CallContext for $name {
            const KEY: &'static str = $key;
            const SENSITIVE: bool = $sensitive;
            fn parse(_: &str) -> Result<Self, &'static str> {
                Ok(Self)
            }
        }
    };
}
key!(Session, "session", true);
key!(UploadKey, "uploadKey", true);
key!(Region, "region", false);

fn session() -> Router<(), ()> {
    Router::<()>::new().then(|(), _: Session| async { Ok::<_, String>(()) })
}

fn router() -> RouterPlan<()> {
    session()
        .query("a", |()| async { Ok::<_, String>(1) })
        .mutation("b", |()| async { Ok::<_, String>(1) })
        .compile()
        .unwrap()
}

fn hashes(http: HttpContext, router: RouterPlan<()>) -> (String, String) {
    let plan = http.compile(router).unwrap();
    let contract = plan.contract();
    let manifest = contract.types().operation_manifest().unwrap();
    (manifest.contract_hash(), contract.http_plan_hash().unwrap())
}

#[test]
fn the_plan_hash_covers_everything_only_http_adds() {
    let bearer = || HttpContext::new().bearer::<Session>();
    let (contract, plan) = hashes(bearer(), router());
    let digest = plan.strip_prefix("http-v1-").unwrap();
    assert_eq!(digest.len(), 24);
    assert!(
        digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );

    // Another header, scheme or route-only key is another plan for the same contract.
    let variants = [
        HttpContext::new().header::<Session>("authorization"),
        HttpContext::new().header::<Session>("x-session"),
        HttpContext::new().api_key::<Session>("x-session"),
        bearer()
            .api_key::<UploadKey>("x-key")
            .include_context::<UploadKey>(),
        bearer()
            .header::<Region>("x-key")
            .include_context::<Region>(),
    ];
    let mut plans = BTreeSet::from([plan.clone()]);
    for http in variants {
        let (same, other) = hashes(http, router());
        assert_eq!(same, contract);
        assert!(plans.insert(other));
    }

    // Registration order does not matter. What a procedure is does.
    let reordered = session()
        .mutation("b", |()| async { Ok::<_, String>(1) })
        .query("a", |()| async { Ok::<_, String>(1) });
    assert_eq!(
        hashes(bearer(), reordered.compile().unwrap()),
        (contract, plan)
    );
    let both_posts = session()
        .mutation("a", |()| async { Ok::<_, String>(1) })
        .mutation("b", |()| async { Ok::<_, String>(1) });
    assert!(plans.insert(hashes(bearer(), both_posts.compile().unwrap()).1));
}

#[test]
fn bindings_carry_both_hashes_and_the_keys_only_file_routes_use() {
    let plan = HttpContext::new()
        .bearer::<Session>()
        .api_key::<UploadKey>("x-upload-key")
        .header::<Region>("x-region")
        .include_context::<(UploadKey, Region)>()
        .compile(router())
        .unwrap();
    let hash = plan.contract().http_plan_hash().unwrap();
    let ts = rspc::Typescript::default();
    let bindings = plan.export_typescript(&ts).unwrap();
    for expected in [
        &*format!(r#"export const httpPlanHash = "{hash}" as const;"#),
        "\tcontractHash,\n\thttpPlanHash,\n",
        r#"uploadKey: {"http":"x-upload-key","secret":true},"#,
        r#"region: {"http":"x-region","secret":false},"#,
        r#"& import("@rspc/client").RouteContext<{ region: "public"; uploadKey: "secret"; }>"#,
    ] {
        assert!(
            bindings.contains(expected),
            "missing {expected}:\n{bindings}"
        );
    }
    let manifest = plan.export_manifest(&ts).unwrap();
    assert!(manifest.contains(&format!(r#""httpPlanHash":"{hash}""#)));
    assert!(manifest.contains(r#""routeContext":["#));
}
