use std::sync::Arc;

use rspc::Router;
use rspc_axum::Endpoint;
use tokio::{net::TcpListener, sync::RwLock};

#[derive(Clone, serde::Serialize, specta::Type)]
struct Todo {
    id: u32,
    done: bool,
}

type State = Arc<RwLock<Todo>>;

async fn get(state: State, id: u32) -> Result<Todo, String> {
    let todo = state.read().await;
    if todo.id != id {
        return Err("Unknown todo".into());
    }
    Ok(todo.clone())
}

async fn complete(state: State, id: u32) -> Result<(), String> {
    let mut todo = state.write().await;
    if todo.id != id {
        return Err("Unknown todo".into());
    }
    todo.done = true;
    Ok(())
}

#[tokio::main]
async fn main() {
    let todos = Router::new()
        .query("get", get)
        .mutation("complete", complete);
    let plan = Router::new().nest("todos", todos).compile().unwrap();

    if std::env::args().nth(1).as_deref() == Some("--export") {
        rspc::Typescript::default()
            .export_to("bindings.ts", plan.contract())
            .unwrap();
        return;
    }

    let (procedures, _) = plan.bind();
    let state = Arc::new(RwLock::new(Todo { id: 1, done: false }));
    let app = Endpoint::new(procedures, move |()| state.clone()).mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
