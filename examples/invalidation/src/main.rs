use std::{sync::Arc, time::Duration};

use rspc::{Mutation, Procedure, ProcedureExt, Query, Router};
use rspc_axum::{Endpoint, SingleFlight};
use tokio::{net::TcpListener, sync::RwLock};

#[derive(Clone, serde::Serialize, specta::Type)]
struct Todo {
    id: u32,
    done: bool,
}

type Todos = Arc<RwLock<Vec<Todo>>>;

fn get() -> Query<Todos, u32, Todo, String> {
    Procedure::builder::<String>().query(|todos: Todos, id| async move {
        todos
            .read()
            .await
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| "Unknown todo".into())
    })
}

fn list() -> Query<Todos, bool, Vec<Todo>, String> {
    Procedure::builder::<String>().query(|todos: Todos, done| async move {
        Ok(todos
            .read()
            .await
            .iter()
            .filter(|t| t.done == done)
            .cloned()
            .collect())
    })
}

fn complete() -> Mutation<Todos, u32, (), String> {
    Procedure::builder::<String>().mutation_with_invalidation(
        |todos: Todos, id, changes| async move {
            let mut todos = todos.write().await;
            let todo = todos
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Unknown todo")?;

            // Only this detail changed, but the todo moved between both lists.
            changes.invalidate(get.at(id)).map_err(|e| e.to_string())?;
            changes
                .invalidate_all(list.reference())
                .map_err(|e| e.to_string())?;
            todo.done = true;
            Ok(())
        },
    )
}

#[tokio::main]
async fn main() {
    let router = Router::new()
        .single_flight(true)
        .register("get", get)
        .register("list", list)
        .register("complete", complete);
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
