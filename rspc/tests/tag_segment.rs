//! `TagSegment` implemented downstream with only `rspc::freshness::{TagPath, TagSegment}`.
#![allow(clippy::unwrap_used)]

use std::{num::NonZeroU32, rc::Rc, sync::Arc};

use futures_executor::block_on;
use rspc::{
    Deps, Freshness, Router, TestCaller,
    freshness::{Tag, TagPath, TagSegment},
    mutation, query,
};
use rspc_procedure::freshness::{tag_matches, tags_hit};

struct Slug(String);

impl TagSegment for Slug {
    fn write_segment(&self, out: &mut TagPath) {
        out.push_segment(&self.0);
    }
}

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

#[test]
fn downstream_newtypes_and_pointers_are_tag_fields() {
    use ShopTag::*;
    let line = Line {
        order: OrderId(42),
        sku: Slug("mug".into()),
    };
    for (tag, expected) in [
        (All, "ShopTag"),
        (Post(Slug("hello-world".into())), "ShopTag/Post/hello-world"),
        (Order(OrderId(42)), "ShopTag/Order/42"),
        (line, "ShopTag/Line/42/mug"),
        (Boxed(Box::new(Slug("x".into()))), "ShopTag/Boxed/x"),
        (Shared(Arc::from("y")), "ShopTag/Shared/y"),
        (Counted(Rc::new(OrderId(3))), "ShopTag/Counted/3"),
        (Shelf(NonZeroU32::new(9).unwrap()), "ShopTag/Shelf/9"),
    ] {
        assert_eq!(tag.canonical_key(), expected);
    }
    assert_eq!(Scoped::Id(OrderId(7)).canonical_key(), "Scoped/Id/7");
}

#[test]
fn downstream_segments_are_escaped_by_tag_path() {
    let post = |slug: &str| ShopTag::Post(Slug(slug.into())).canonical_key();
    let forged = post("a/b%c");
    assert_eq!(forged, "ShopTag/Post/a%2Fb%25c");
    assert!(!tag_matches(&forged, &post("a")));
}

// Both test routers echo the supplied ID and record a dynamic read and a static write.
fn wire_tags<T: serde::Serialize + serde::de::DeserializeOwned>(
    caller: &TestCaller<()>,
    (query, id): (&str, T),
    (mutation, input): (&str, T),
) -> (Vec<String>, Vec<String>) {
    let read =
        block_on(caller.query_by_key_fresh::<_, T, String>((), query, &id, None, &[])).unwrap();
    let write =
        block_on(caller.mutation_by_key_fresh::<_, T, String>((), mutation, &input, &[])).unwrap();
    (
        read.fresh().unwrap().tags.clone(),
        write.change.unwrap().tags,
    )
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

    let (read, writes) = wire_tags(&caller, ("order", 42u64), ("publish", 1));
    assert_eq!(read, ["ShopTag/Order/42"]);
    assert_eq!(writes, ["ShopTag/Post/news%2Ftoday"]);

    let all =
        block_on(caller.query_by_key_fresh::<_, u64, String>((), "posts", &(), None, &[])).unwrap();
    assert!(tags_hit(&all.fresh().unwrap().tags, &writes));
    assert!(!tags_hit(&read, &writes));
}

#[cfg(feature = "uuid")]
mod uuid_fields {
    use super::*;
    use uuid::Uuid;

    const DEVICE: &str = "00000000-0000-0000-0000-000000000001";
    const CANONICAL: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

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
    fn derive_accepts_uuids_and_uuid_newtypes() {
        use UserTag::*;
        let id = Uuid::parse_str("67E55044-10B1-426F-9247-BB680E5FE0C8").unwrap();
        assert_eq!(id.to_string(), CANONICAL);
        let user = UserId(id);
        let device = Uuid::from_u128(1);
        for (tag, field) in [
            (Id(id), "Id"),
            (Shared(Arc::new(id)), "Shared"),
            (Profile(user), "Profile"),
        ] {
            assert_eq!(tag.canonical_key(), format!("UserTag/{field}/{CANONICAL}"));
        }
        assert_eq!(
            Session { user, device }.canonical_key(),
            format!("UserTag/Session/{CANONICAL}/{DEVICE}")
        );
        let profile = Profile(user).canonical_key();
        assert!(tag_matches(&All.canonical_key(), &profile));
        assert!(!tag_matches(
            &profile,
            &Profile(UserId(device)).canonical_key()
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

        let (read, writes) = wire_tags(&caller, ("user", 1u32), ("rename", 1));
        assert_eq!(read, [format!("UserTag/Profile/{DEVICE}")]);
        assert_eq!(writes, [format!("UserTag/Id/{DEVICE}")]);
    }
}
