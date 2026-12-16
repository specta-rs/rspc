use std::sync::Arc;

use rspc::{CollectionInput, Invalidator, Router};
use rspc_axum::Endpoint;
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::{net::TcpListener, sync::RwLock};

#[derive(Clone, PartialEq, Deserialize, Serialize, Type)]
struct Bucket {
    project: String,
    done: bool,
}

#[derive(Deserialize, Type)]
struct Page {
    #[serde(flatten)]
    bucket: Bucket,
    cursor: u32,
}

impl CollectionInput for Page {
    type Key = Bucket;
}

#[derive(Clone, Deserialize, Serialize, Type)]
struct Todo {
    id: u32,
    bucket: Bucket,
}

type Todos = Arc<RwLock<Vec<Todo>>>;

async fn get(todos: Todos, id: u32) -> Result<Todo, String> {
    todos
        .read()
        .await
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or("Unknown todo".into())
}

async fn list(todos: Todos, page: Page) -> Result<Vec<Todo>, String> {
    Ok(todos
        .read()
        .await
        .iter()
        .filter(|t| t.bucket == page.bucket)
        .skip(page.cursor as usize)
        .take(2)
        .cloned()
        .collect())
}

async fn count(todos: Todos, bucket: Bucket) -> Result<u32, String> {
    Ok(todos
        .read()
        .await
        .iter()
        .filter(|t| t.bucket == bucket)
        .count() as u32)
}

async fn move_todo(todos: Todos, update: Todo, changes: Invalidator) -> Result<(), String> {
    let mut todos = todos.write().await;
    let todo = todos
        .iter_mut()
        .find(|t| t.id == update.id)
        .ok_or("Unknown todo")?;
    // Capture both memberships while holding the write lock, before changing the row.
    changes
        .invalidate(get, todo.id)
        .map_err(|e| e.to_string())?;
    for bucket in [&todo.bucket, &update.bucket] {
        changes
            .invalidate_collection(list, bucket.clone())
            .map_err(|e| e.to_string())?;
        changes
            .invalidate(count, bucket.clone())
            .map_err(|e| e.to_string())?;
    }
    *todo = update;
    Ok(())
}

#[tokio::main]
async fn main() {
    let router = Router::new()
        .single_flight(true)
        .query("get", get)
        .query("list", list)
        .query("count", count)
        .mutation("move", move_todo);
    let (procedures, types) = Router::new().nest("todos", router).build().unwrap();
    rspc::Typescript::default()
        .export_to(
            concat!(env!("CARGO_MANIFEST_DIR"), "/collections.ts"),
            &types,
        )
        .unwrap();

    let todos: Todos = Arc::new(RwLock::new(
        (7..=9)
            .map(|id| Todo {
                id,
                bucket: Bucket {
                    project: "A".into(),
                    done: false,
                },
            })
            .collect(),
    ));
    let app = Endpoint::new(procedures, move |()| todos.clone()).mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
