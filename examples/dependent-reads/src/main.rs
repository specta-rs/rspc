use std::{collections::BTreeMap, sync::Arc, time::Duration};

use rspc::{Procedure, Query, Router, query};
use rspc_axum::Endpoint;
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::{net::TcpListener, sync::RwLock};

const PAGE_LIMIT: u8 = 25;
const BULK_LIMIT: usize = 24;

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct PostId(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Type)]
struct AuthorId(u32);

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
struct Post {
    id: PostId,
    author_id: AuthorId,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
struct Author {
    id: AuthorId,
    name: String,
}

#[derive(Debug, Serialize, Deserialize, Type)]
enum ReadError {
    PostsDenied,
    PageTooLarge,
    AuthorsDenied,
    TooManyAuthors,
}

impl rspc::Error for ReadError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }
}

#[derive(Clone)]
struct Viewer {
    can_read_posts: bool,
    can_read_authors: bool,
    hidden: AuthorId,
    posts: Arc<Vec<Post>>,
    authors: Arc<RwLock<BTreeMap<AuthorId, String>>>,
    #[cfg(test)]
    reads: Arc<std::sync::Mutex<Vec<tests::Read>>>,
}

fn fixture() -> Viewer {
    let posts = (0..25)
        .map(|i| Post {
            id: PostId(100 - i),
            author_id: AuthorId(1 + i % 6),
        })
        .collect();
    let authors = (1..=6)
        .map(|i| (AuthorId(i), format!("Author {i}")))
        .collect();
    Viewer {
        can_read_posts: true,
        can_read_authors: true,
        hidden: AuthorId(3),
        posts: Arc::new(posts),
        authors: Arc::new(RwLock::new(authors)),
        #[cfg(test)]
        reads: Arc::default(),
    }
}

// These are authorized Rust reads. They also back the standalone queries.
// Internal calls do not run another route's middleware.
async fn posts(viewer: Viewer, limit: u8) -> Result<Vec<Post>, ReadError> {
    #[cfg(test)]
    viewer.reads.lock().unwrap().push(tests::Read::Posts);
    if !viewer.can_read_posts {
        return Err(ReadError::PostsDenied);
    }
    if limit > PAGE_LIMIT {
        return Err(ReadError::PageTooLarge);
    }
    Ok(viewer.posts.iter().take(limit.into()).cloned().collect())
}

async fn authors(viewer: Viewer, ids: Vec<AuthorId>) -> Result<Vec<Author>, ReadError> {
    #[cfg(test)]
    viewer
        .reads
        .lock()
        .unwrap()
        .push(tests::Read::Authors(ids.clone()));
    if !viewer.can_read_authors {
        return Err(ReadError::AuthorsDenied);
    }
    if ids.len() > BULK_LIMIT {
        return Err(ReadError::TooManyAuthors);
    }
    let table = viewer.authors.read().await;
    Ok(ids
        .into_iter()
        .filter(|id| *id != viewer.hidden)
        .filter_map(|id| {
            Some(Author {
                id,
                name: table.get(&id)?.clone(),
            })
        })
        .collect())
}

// Stable first occurrence. Check before dispatch, even for a 25-row page.
fn distinct(ids: impl Iterator<Item = AuthorId>) -> Result<Vec<AuthorId>, ReadError> {
    let mut keys = Vec::new();
    for id in ids {
        if !keys.contains(&id) {
            if keys.len() == BULK_LIMIT {
                return Err(ReadError::TooManyAuthors);
            }
            keys.push(id);
        }
    }
    Ok(keys)
}

#[derive(Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
struct FeedInput {
    limit: u8,
    include_authors: bool,
}

#[derive(Debug, Serialize, Deserialize, Type)]
struct Feed {
    posts: Vec<Post>,
    authors: Option<Vec<Author>>,
}

// Ordinary Rust composition. Return each visible profile at most once.
async fn feed(viewer: Viewer, input: FeedInput) -> Result<Feed, ReadError> {
    let posts = posts(viewer.clone(), input.limit).await?;
    let authors = if input.include_authors {
        let ids = distinct(posts.iter().map(|post| post.author_id))?;
        Some(authors(viewer, ids).await?)
    } else {
        None
    };
    Ok(Feed { posts, authors })
}

#[derive(Debug, Serialize, Deserialize, Type)]
struct PostWithAuthor {
    post: Post,
    author: Option<Author>,
}

fn posts_with_authors() -> Query<Viewer, u8, Vec<PostWithAuthor>, ReadError> {
    let source = posts;
    let key: fn(&Post) -> AuthorId = |post| post.author_id;
    let target = authors;

    Procedure::builder::<ReadError>()
        .setup(move |state, _| {
            // Check the exact function items, even if routes are nested or renamed.
            assert!(
                query(source).reference().key(state).is_some(),
                "missing posts query"
            );
            assert!(
                query(target).reference().key(state).is_some(),
                "missing authors query"
            );
        })
        .query(move |viewer: Viewer, limit| async move {
            let posts = source(viewer.clone(), limit).await?;
            let ids = distinct(posts.iter().map(key))?;
            let by_id: BTreeMap<_, _> = target(viewer, ids)
                .await?
                .into_iter()
                .map(|author| (author.id, author))
                .collect();
            Ok(posts
                .into_iter()
                .map(|post| PostWithAuthor {
                    author: by_id.get(&key(&post)).cloned(),
                    post,
                })
                .collect::<Vec<_>>())
        })
}

fn router() -> Router<Viewer> {
    Router::new()
        .timeout(Some(Duration::from_secs(1)))
        .response_limit(Some(8 * 1024))
        .query("posts", posts)
        .query("authors", authors)
        .query("feed", feed)
        .register("postsWithAuthors", posts_with_authors)
}

#[tokio::main]
async fn main() {
    let (procedures, types) = router().build().unwrap();
    rspc::Typescript::default()
        .export_to(concat!(env!("CARGO_MANIFEST_DIR"), "/bindings.ts"), &types)
        .unwrap();
    let viewer = fixture();
    let app = Endpoint::new(procedures, move |()| viewer.clone())
        .body_limit(1024)
        .mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests;
