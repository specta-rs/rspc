use std::{sync::Arc, time::Duration};

use rspc::{mutation, Invalidator, Router};
use rspc_axum::{Endpoint, SingleFlight};
use tokio::{net::TcpListener, sync::RwLock};

#[derive(Clone, serde::Serialize, specta::Type)]
struct Todo {
    id: u32,
    done: bool,
}

type Todos = Arc<RwLock<Vec<Todo>>>;

async fn get(todos: Todos, id: u32) -> Result<Todo, String> {
    todos
        .read()
        .await
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or_else(|| "Unknown todo".into())
}

async fn list(todos: Todos, done: bool) -> Result<Vec<Todo>, String> {
    Ok(todos
        .read()
        .await
        .iter()
        .filter(|t| t.done == done)
        .cloned()
        .collect())
}

#[derive(serde::Serialize, serde::Deserialize, specta::Type)]
struct Created {
    id: u32,
}

async fn create(todos: Todos, changes: Invalidator) -> Result<Created, String> {
    let mut todos = todos.write().await;
    let id = todos.last().map_or(1, |todo| todo.id + 1);
    changes.invalidate(get, id).map_err(|e| e.to_string())?;
    todos.push(Todo { id, done: false });
    Ok(Created { id })
}

async fn complete(todos: Todos, id: u32, changes: Invalidator) -> Result<(), String> {
    let mut todos = todos.write().await;
    let todo = todos
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or("Unknown todo")?;
    // Only this detail changed, but the todo moved between both lists.
    changes.invalidate(get, id).map_err(|e| e.to_string())?;
    todo.done = true;
    Ok(())
}

#[tokio::main]
async fn main() {
    let router = Router::new()
        .single_flight(true)
        .query("get", get)
        .query("list", list)
        .procedure(
            "create",
            mutation(create)
                .created_detail(get, |created| created.id)
                .invalidates_all(list),
        )
        .procedure("complete", mutation(complete).invalidates_all(list));
    let (procedures, types) = Router::new().nest("todos", router).build().unwrap();
    rspc::Typescript::default()
        .export_to(concat!(env!("CARGO_MANIFEST_DIR"), "/bindings.ts"), &types)
        .unwrap();

    let todos = Arc::new(RwLock::new(vec![
        Todo { id: 1, done: false },
        Todo { id: 2, done: false },
    ]));
    let app = Endpoint::new(procedures, move |()| todos.clone())
        .single_flight(
            SingleFlight::new()
                .max_reads(2)
                .timeout(Duration::from_millis(250)),
        )
        .mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
