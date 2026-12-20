//! `TagSegment` implemented downstream with only `rspc::freshness::{TagPath, TagSegment}`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{num::NonZeroU32, rc::Rc, sync::Arc};

use futures_executor::block_on;
use rspc::{
    Deps, Freshness, Router, TestCaller,
    freshness::{Tag, TagPath, TagSegment},
    mutation, query,
};

/// A string newtype that pushes its own segment.
struct Slug(String);

impl TagSegment for Slug {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(&self.0);
    }
}

/// An integer newtype that delegates to the wrapped value.
#[derive(Clone, Copy)]
struct OrderId(u64);

impl TagSegment for OrderId {
    fn write_segment(&self, out: &mut TagPath) {
        self.0.write_segment(out);
    }
}

#[derive(rspc::Tag)]
enum ShopTag {
    #[tag(all)]
    All,
    Post(Slug),
    Order(OrderId),
    Line {
        order: OrderId,
        sku: Slug,
    },
    Boxed(Box<Slug>),
    Shared(Arc<str>),
    Counted(Rc<OrderId>),
    Shelf(NonZeroU32),
}

#[derive(rspc::Tag)]
enum Scoped<T> {
    Id(T),
}

fn key(tag: impl Tag) -> String {
    tag.canonical_key()
}

#[test]
fn downstream_newtypes_are_tag_fields() {
    assert_eq!(key(ShopTag::All), "ShopTag");
    assert_eq!(
        key(ShopTag::Post(Slug("hello-world".into()))),
        "ShopTag/Post/hello-world"
    );
    assert_eq!(key(ShopTag::Order(OrderId(42))), "ShopTag/Order/42");
    assert_eq!(
        key(ShopTag::Line {
            order: OrderId(42),
            sku: Slug("mug".into()),
        }),
        "ShopTag/Line/42/mug"
    );
    // A generic tag enum accepts the newtype through its `T: TagSegment` bound.
    assert_eq!(key(Scoped::Id(OrderId(7))), "Scoped/Id/7");
}

#[test]
fn downstream_segments_are_escaped_by_tag_path() {
    // `push_segment` escapes for the implementation, so a value cannot forge a separator.
    let forged = key(ShopTag::Post(Slug("a/b%c".into())));
    assert_eq!(forged, "ShopTag/Post/a%2Fb%25c");
    assert!(!rspc_procedure::freshness::tag_matches(
        &forged,
        &key(ShopTag::Post(Slug("a".into()))),
    ));
}

#[test]
fn pointer_and_non_zero_fields_encode_like_the_value() {
    assert_eq!(
        key(ShopTag::Boxed(Box::new(Slug("x".into())))),
        "ShopTag/Boxed/x"
    );
    assert_eq!(key(ShopTag::Shared(Arc::from("y"))), "ShopTag/Shared/y");
    assert_eq!(
        key(ShopTag::Counted(Rc::new(OrderId(3)))),
        "ShopTag/Counted/3"
    );
    assert_eq!(
        key(ShopTag::Shelf(NonZeroU32::new(9).unwrap())),
        "ShopTag/Shelf/9"
    );
}

#[test]
fn downstream_newtype_tags_reach_the_wire() {
    let router = Router::<()>::new()
        .freshness(Freshness::stateless())
        .query("order", |_: (), id: u64, deps: Deps| async move {
            deps.read(ShopTag::Order(OrderId(id)));
            Ok::<_, String>(id)
        })
        .procedure(
            "publish",
            mutation(|_: (), id: u64| async move { Ok::<_, String>(id) })
                .writes([ShopTag::Post(Slug("news/today".into()))]),
        )
        .procedure(
            "posts",
            query(|_: ()| async move { Ok::<_, String>(0u64) }).reads([ShopTag::All]),
        );
    let caller = TestCaller::new(router).unwrap();

    let read =
        block_on(caller.query_by_key_fresh::<_, u64, String>((), "order", &42u64, None, &[]))
            .unwrap();
    assert_eq!(read.fresh().unwrap().tags, ["ShopTag/Order/42"]);

    let write = block_on(caller.mutation_by_key_fresh::<_, u64, String>((), "publish", &1u64, &[]))
        .unwrap();
    let change = write.change.unwrap();
    assert_eq!(change.tags, ["ShopTag/Post/news%2Ftoday"]);

    // The newtype write invalidates a query that reads the whole enum, and nothing narrower.
    let all =
        block_on(caller.query_by_key_fresh::<_, u64, String>((), "posts", &(), None, &[])).unwrap();
    assert!(rspc_procedure::freshness::tags_hit(
        &all.fresh().unwrap().tags,
        &change.tags
    ));
    assert!(!rspc_procedure::freshness::tags_hit(
        &read.fresh().unwrap().tags,
        &change.tags
    ));
}

#[cfg(feature = "uuid")]
mod uuid_fields {
    use super::*;
    use uuid::Uuid;

    const RAW: &str = "67E55044-10B1-426F-9247-BB680E5FE0C8";
    const CANONICAL: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

    /// A downstream ID newtype over `Uuid`.
    #[derive(Clone, Copy)]
    struct UserId(Uuid);

    impl TagSegment for UserId {
        fn write_segment(&self, out: &mut TagPath) {
            self.0.write_segment(out);
        }
    }

    #[derive(rspc::Tag)]
    enum UserTag {
        #[tag(all)]
        All,
        Id(Uuid),
        Profile(UserId),
        Session {
            user: UserId,
            device: Uuid,
        },
        Shared(Arc<Uuid>),
    }

    #[test]
    fn derive_accepts_uuid_fields_directly() {
        let id = Uuid::parse_str(RAW).unwrap();
        assert_eq!(key(UserTag::Id(id)), format!("UserTag/Id/{CANONICAL}"));
        assert_eq!(
            key(UserTag::Shared(Arc::new(id))),
            format!("UserTag/Shared/{CANONICAL}")
        );
        // The segment is the same text `Display` and JSON produce.
        assert_eq!(id.to_string(), CANONICAL);
    }

    #[test]
    fn uuid_newtype_implements_tag_segment_without_private_paths() {
        let user = UserId(Uuid::parse_str(RAW).unwrap());
        let device = Uuid::from_u128(1);
        assert_eq!(
            key(UserTag::Profile(user)),
            format!("UserTag/Profile/{CANONICAL}")
        );
        assert_eq!(
            key(UserTag::Session { user, device }),
            format!("UserTag/Session/{CANONICAL}/00000000-0000-0000-0000-000000000001")
        );
        assert!(rspc_procedure::freshness::tag_matches(
            &key(UserTag::All),
            &key(UserTag::Profile(user)),
        ));
        assert!(!rspc_procedure::freshness::tag_matches(
            &key(UserTag::Profile(user)),
            &key(UserTag::Profile(UserId(device))),
        ));
    }

    #[test]
    fn uuid_tags_reach_the_wire() {
        let router = Router::<()>::new()
            .freshness(Freshness::stateless())
            .query("user", |_: (), id: u32, deps: Deps| async move {
                deps.read(UserTag::Profile(UserId(Uuid::from_u128(id.into()))));
                Ok::<_, String>(id)
            })
            .procedure(
                "rename",
                mutation(|_: (), id: u32| async move { Ok::<_, String>(id) })
                    .writes([UserTag::Id(Uuid::from_u128(1))]),
            );
        let caller = TestCaller::new(router).unwrap();

        let read =
            block_on(caller.query_by_key_fresh::<_, u32, String>((), "user", &1u32, None, &[]))
                .unwrap();
        assert_eq!(
            read.fresh().unwrap().tags,
            ["UserTag/Profile/00000000-0000-0000-0000-000000000001"]
        );
        let write =
            block_on(caller.mutation_by_key_fresh::<_, u32, String>((), "rename", &1u32, &[]))
                .unwrap();
        assert_eq!(
            write.change.unwrap().tags,
            ["UserTag/Id/00000000-0000-0000-0000-000000000001"]
        );
    }
}
