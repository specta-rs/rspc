use rspc::{ProcedureExt, TestCaller, TestError};

use super::*;

#[derive(Debug, PartialEq)]
pub(super) enum Read {
    Posts,
    Authors(Vec<AuthorId>),
}

#[tokio::test]
async fn one_lookup_for_six_keys_and_viewer_specific_rows() {
    let rpc = TestCaller::new(router()).unwrap();
    let mut viewer = fixture();
    viewer.authors.write().await.remove(&AuthorId(5));
    let rows = rpc
        .call(viewer.clone(), posts_with_authors.at(25))
        .await
        .unwrap();
    let keys = (1..=6).map(AuthorId).collect();
    assert_eq!(
        *viewer.reads.lock().unwrap(),
        [Read::Posts, Read::Authors(keys)]
    );
    assert_eq!(rows.len(), 25);
    for (i, row) in rows.iter().enumerate() {
        let id = AuthorId(1 + i as u32 % 6);
        assert_eq!(row.post.id.0, 100 - i as u32);
        assert_eq!(
            row.author.as_ref().map(|a| a.id),
            (!matches!(id.0, 3 | 5)).then_some(id)
        );
    }
    viewer.hidden = AuthorId(1);
    let next = rpc.call(viewer, posts_with_authors.at(3)).await.unwrap();
    assert!(next[0].author.is_none());
    assert_eq!(next[2].author.as_ref().unwrap().id, AuthorId(3));
}

#[tokio::test]
async fn required_reads_fail_as_a_unit_but_feed_can_skip_authors() {
    let rpc = TestCaller::new(router()).unwrap();
    let mut viewer = fixture();
    viewer.can_read_posts = false;
    viewer.can_read_authors = false;
    assert!(matches!(
        rpc.call(viewer.clone(), posts_with_authors.at(25)).await,
        Err(TestError::Domain(ReadError::PostsDenied))
    ));
    viewer.can_read_posts = true;
    let input = |include_authors| FeedInput {
        limit: 25,
        include_authors,
    };
    let bare = rpc.query(viewer.clone(), feed, input(false)).await.unwrap();
    assert!(bare.authors.is_none());
    assert_eq!(*viewer.reads.lock().unwrap(), [Read::Posts, Read::Posts]);
    assert!(matches!(
        rpc.call(viewer.clone(), posts_with_authors.at(25)).await,
        Err(TestError::Domain(ReadError::AuthorsDenied))
    ));
    assert!(matches!(
        rpc.query(viewer, feed, input(true)).await,
        Err(TestError::Domain(ReadError::AuthorsDenied))
    ));
}

#[tokio::test]
async fn reject_oversized_pages_and_key_sets_before_the_target() {
    let rpc = TestCaller::new(router()).unwrap();
    let mut viewer = fixture();
    for post in Arc::make_mut(&mut viewer.posts) {
        post.author_id = AuthorId(post.id.0);
    }
    assert!(matches!(
        rpc.call(viewer.clone(), posts_with_authors.at(26)).await,
        Err(TestError::Domain(ReadError::PageTooLarge))
    ));
    assert!(matches!(
        rpc.call(viewer.clone(), posts_with_authors.at(25)).await,
        Err(TestError::Domain(ReadError::TooManyAuthors))
    ));
    assert_eq!(*viewer.reads.lock().unwrap(), [Read::Posts, Read::Posts]);
    assert_eq!(
        rpc.call(viewer, posts_with_authors.at(24))
            .await
            .unwrap()
            .len(),
        24
    );
}

#[tokio::test]
async fn cancelling_or_timing_out_drops_the_pending_bulk_read() {
    let viewer = fixture();
    let rpc = TestCaller::new(router().timeout(Some(Duration::from_millis(50)))).unwrap();
    let _blocked = viewer.authors.write().await;
    let mut call = Box::pin(rpc.call(viewer.clone(), posts_with_authors.at(25)));
    tokio::select! {
        biased;
        result = &mut call => panic!("read finished while blocked: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    assert!(matches!(
        viewer.reads.lock().unwrap().as_slice(),
        [Read::Posts, Read::Authors(_)]
    ));
    assert!(Arc::strong_count(&viewer.authors) > 1);
    drop(call);
    assert_eq!(Arc::strong_count(&viewer.authors), 1);

    assert!(matches!(
        rpc.call(viewer.clone(), posts_with_authors.at(25)).await,
        Err(TestError::Timeout)
    ));
    assert_eq!(Arc::strong_count(&viewer.authors), 1);
}

#[tokio::test]
async fn response_budget_covers_realigned_output() {
    let rpc = TestCaller::new(router()).unwrap();
    let viewer = fixture();
    viewer
        .authors
        .write()
        .await
        .insert(AuthorId(1), "x".repeat(2048));
    let result = rpc.call(viewer, posts_with_authors.at(25)).await;
    assert!(
        matches!(result, Err(TestError::Internal(message)) if message.contains("exceeded limit"))
    );
}

#[test]
#[should_panic(expected = "missing authors query")]
fn same_signature_does_not_substitute_for_the_declared_target() {
    async fn other(viewer: Viewer, ids: Vec<AuthorId>) -> Result<Vec<Author>, ReadError> {
        authors(viewer, ids).await
    }
    let _ = Router::new()
        .query("posts", posts)
        .query("authors", other)
        .register("postsWithAuthors", posts_with_authors)
        .build();
}

#[test]
fn bindings_are_current() {
    let (_, types) = router().build().unwrap();
    let generated = rspc::Typescript::default().export(&types).unwrap();
    assert_eq!(generated, include_str!("../bindings.ts"));
}
