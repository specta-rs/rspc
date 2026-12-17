use std::{sync::Arc, time::Duration};

use axum::{
    Router as AxumRouter,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use rspc::{Deps, Freshness, Router, Tag, freshness::InMemoryChangeLog, mutation, query};
use rspc_axum::{ChangeCursor, ChangeFeed, Endpoint, SingleFlight};
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::{net::TcpListener, sync::RwLock};

#[derive(Tag)]
enum TodoTag {
    #[tag(all)]
    All,
    Id(u32),
    Bucket(bool),
}

#[derive(Tag)]
enum AppTag {
    Todos(TodoTag),
    Notice,
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct Todo {
    id: u32,
    done: bool,
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct ListInput {
    done: bool,
    cursor: Option<u32>,
    limit: u32,
}

#[derive(Clone, Serialize, Deserialize, Type)]
struct TodoPage {
    items: Vec<Todo>,
    next_cursor: Option<u32>,
}

#[derive(Clone)]
struct Ctx {
    tenant: String,
    todos: Arc<RwLock<Vec<Todo>>>,
    notice: Arc<RwLock<Option<String>>>,
}

async fn get_todo(ctx: Ctx, id: u32, deps: Deps) -> Result<Todo, String> {
    deps.read(AppTag::Todos(TodoTag::Id(id)));
    ctx.todos
        .read()
        .await
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or_else(|| "Unknown todo".into())
}

async fn list(ctx: Ctx, input: ListInput, deps: Deps) -> Result<TodoPage, String> {
    deps.read(AppTag::Todos(TodoTag::Bucket(input.done)));
    let filtered: Vec<Todo> = ctx
        .todos
        .read()
        .await
        .iter()
        .filter(|t| t.done == input.done)
        .cloned()
        .collect();
    let start = input.cursor.unwrap_or(0) as usize;
    let limit = (input.limit as usize).max(1);
    let end = (start + limit).min(filtered.len());
    let items = if start < filtered.len() {
        filtered[start..end].to_vec()
    } else {
        Vec::new()
    };
    let next_cursor = (end < filtered.len()).then_some(end as u32);
    Ok(TodoPage { items, next_cursor })
}

async fn count(ctx: Ctx) -> Result<u32, String> {
    Ok(ctx.todos.read().await.len() as u32)
}

async fn get_notice(ctx: Ctx) -> Result<String, String> {
    ctx.notice
        .read()
        .await
        .clone()
        .ok_or_else(|| "Notice deleted".into())
}

async fn complete(ctx: Ctx, id: u32, deps: Deps) -> Result<Todo, String> {
    let mut todos = ctx.todos.write().await;
    let todo = todos
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or("Unknown todo")?;
    todo.done = true;
    deps.write_all([
        AppTag::Todos(TodoTag::Id(id)),
        AppTag::Todos(TodoTag::Bucket(false)),
        AppTag::Todos(TodoTag::Bucket(true)),
    ]);
    Ok(todo.clone())
}

async fn create(ctx: Ctx) -> Result<Todo, String> {
    let mut todos = ctx.todos.write().await;
    let next_id = todos.iter().map(|t| t.id).max().unwrap_or(0) + 1;
    let todo = Todo {
        id: next_id,
        done: false,
    };
    todos.push(todo.clone());
    Ok(todo)
}

async fn delete_notice(ctx: Ctx) -> Result<(), String> {
    *ctx.notice.write().await = None;
    Ok(())
}

#[tokio::main]
async fn main() {
    let changelog = Arc::new(InMemoryChangeLog::new());

    let todos_router = Router::<Ctx>::new()
        .single_flight(true)
        .query("get", get_todo)
        .procedure(
            "list",
            query(list).next_page(|input: &ListInput, page: &TodoPage| {
                page.next_cursor.map(|cursor| ListInput {
                    cursor: Some(cursor),
                    ..input.clone()
                })
            }),
        )
        .procedure("count", query(count).reads([AppTag::Todos(TodoTag::All)]))
        .procedure("notice", query(get_notice).reads([AppTag::Notice]))
        .mutation("complete", complete)
        .procedure(
            "create",
            mutation(create).writes([AppTag::Todos(TodoTag::Bucket(false))]),
        )
        .procedure(
            "deleteNotice",
            mutation(delete_notice).evicts([AppTag::Notice]),
        );

    let (procedures, types) = Router::<Ctx>::new()
        .freshness(
            Freshness::with_changelog(changelog.clone())
                .scope(|ctx: &Ctx| Some(format!("tenant:{}", ctx.tenant))),
        )
        .nest("todos", todos_router)
        .build()
        .unwrap();

    rspc::Typescript::default()
        .export_to(concat!(env!("CARGO_MANIFEST_DIR"), "/bindings.ts"), &types)
        .unwrap();

    let todos = Arc::new(RwLock::new(vec![
        Todo { id: 1, done: false },
        Todo { id: 2, done: false },
        Todo { id: 3, done: false },
        Todo { id: 4, done: false },
    ]));
    let notice = Arc::new(RwLock::new(Some("maintenance-at-midnight".to_owned())));
    let feed_procedures = procedures.clone();
    let feed_todos = Arc::clone(&todos);
    let feed_notice = Arc::clone(&notice);

    let (rpc, shutdown) = Endpoint::new(procedures, move |headers: HeaderMap| {
        let tenant = headers
            .get("x-tenant")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("acme")
            .to_owned();
        Ctx {
            tenant,
            todos: Arc::clone(&todos),
            notice: Arc::clone(&notice),
        }
    })
    .single_flight(
        SingleFlight::new()
            .max_reads(8)
            .max_infinite_pages(5)
            .timeout(Duration::from_millis(500)),
    )
    .mount_with_shutdown("/rspc");

    // Application owns the `/rspc/_changes` route and reuses the router's scope extractor.
    let feed = ChangeFeed::for_procedures(&feed_procedures)
        .unwrap()
        .with_shutdown(shutdown);
    let app = AxumRouter::new().merge(rpc).route(
        "/rspc/_changes",
        get(move |headers: HeaderMap, cursor: ChangeCursor| {
            let feed = feed.clone();
            let todos = Arc::clone(&feed_todos);
            let notice = Arc::clone(&feed_notice);
            async move {
                let Some(tenant) = headers
                    .get("x-tenant")
                    .and_then(|v| v.to_str().ok())
                    .filter(|t| *t == "acme")
                else {
                    return StatusCode::FORBIDDEN.into_response();
                };
                let ctx = Ctx {
                    tenant: tenant.to_owned(),
                    todos,
                    notice,
                };
                feed.stream_for(&ctx, cursor).await
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
