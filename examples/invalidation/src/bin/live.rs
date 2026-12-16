//! An in-memory feed for one account per session. Every member may see all todo IDs.
use std::sync::Arc;

use futures_util::{stream, Stream, StreamExt};
use rspc::{middleware::Layer, mutation, ContextHeader, ContextHeaderError, Invalidator, Router};
use rspc_axum::{Endpoint, SingleFlight};
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::{
    net::TcpListener,
    sync::{broadcast, Mutex},
};

#[derive(Clone, Serialize, Type)]
struct Todo {
    id: u32,
    done: bool,
}

struct Account {
    todos: [Todo; 2],
    revision: u32,
    revoked: bool,
    events: broadcast::Sender<Option<Commit>>,
}

impl Account {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            todos: [1, 2].map(|id| Todo { id, done: false }),
            revision: 0,
            revoked: false,
            events: broadcast::channel(2).0,
        }))
    }
}

type Accounts = [Arc<Mutex<Account>>; 2];
struct Session {
    account: Arc<Mutex<Account>>,
    guest: bool,
}

struct Login(usize, bool);
impl ContextHeader for Login {
    const KEY: &'static str = "auth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        // Stand-ins for verified sessions. There is no client-selected topic.
        match raw {
            "Bearer alice" => Ok(Self(0, false)),
            "Bearer guest" => Ok(Self(0, true)),
            "Bearer bob" => Ok(Self(1, false)),
            _ => Err(ContextHeaderError::unauthorized("Unknown session")),
        }
    }
}

fn authorize() -> Layer<Accounts, Session, Login, String> {
    Layer::map(|accounts: Accounts, Login(index, guest)| async move {
        let session = Session {
            account: accounts[index].clone(),
            guest,
        };
        drop(session.lock().await?);
        Ok(session)
    })
}

impl Session {
    async fn lock(&self) -> Result<tokio::sync::MutexGuard<'_, Account>, String> {
        let account = self.account.lock().await;
        if self.guest && account.revoked {
            return Err("Revoked".into());
        }
        Ok(account)
    }
}

async fn get(session: Session, id: u32) -> Result<Todo, String> {
    session
        .lock()
        .await?
        .todos
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or("Unknown todo".into())
}

async fn list(session: Session, done: bool) -> Result<Vec<Todo>, String> {
    Ok(session
        .lock()
        .await?
        .todos
        .iter()
        .filter(|t| t.done == done)
        .cloned()
        .collect())
}

#[derive(Deserialize, Type)]
struct Edit {
    todo: u32,
    done: bool,
    nonce: String,
}

#[derive(Clone, Debug)]
struct Commit {
    revision: u32,
    todo: u32,
    nonce: String,
}

async fn edit(session: Session, input: Edit, changes: Invalidator) -> Result<Todo, String> {
    if session.guest
        || input.nonce.len() != 32
        || !input.nonce.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Invalid edit".into());
    }
    let mut account = session.lock().await?;
    let todo = account
        .todos
        .iter_mut()
        .find(|t| t.id == input.todo)
        .ok_or("Unknown todo")?;
    changes
        .invalidate(get, todo.id)
        .map_err(|e| e.to_string())?;
    todo.done = input.done;
    let result = todo.clone();
    account.revision += 1;
    let _ = account.events.send(Some(Commit {
        revision: account.revision,
        todo: input.todo,
        nonce: input.nonce,
    }));
    Ok(result)
}

async fn revoke(session: Session) -> Result<(), String> {
    if session.guest {
        return Err("Denied".into());
    }
    let mut account = session.lock().await?;
    account.revoked = true;
    let _ = account.events.send(None); // Wake idle receivers to recheck membership.
    Ok(())
}

// Project only the two safe descriptors. Future caller-only hints stay private.
#[derive(Serialize, Type)]
struct Hint {
    path: [&'static str; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<u32>,
}

#[derive(Serialize, Type)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Event {
    Ready {
        revision: u32,
    },
    Resync {
        revision: u32,
    },
    Change {
        revision: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        changes: [Hint; 2],
    },
}

async fn watch(session: Session) -> Result<impl Stream<Item = Result<Event, String>>, String> {
    let (receiver, revision) = {
        let account = session.lock().await?;
        (account.events.subscribe(), account.revision)
    };
    let ready = stream::iter([Ok(Event::Ready { revision })]);
    Ok(ready.chain(stream::try_unfold(
        (session, receiver),
        |(session, mut rx)| async move {
            loop {
                let item = rx.recv().await;
                let account = session.lock().await?;
                let event = match item {
                    Ok(None) => continue,
                    Ok(Some(commit)) => Event::Change {
                        revision: commit.revision,
                        id: (!session.guest).then_some(commit.nonce),
                        changes: [
                            Hint {
                                path: ["todos", "list"],
                                input: None,
                            },
                            Hint {
                                path: ["todos", "get"],
                                input: Some(commit.todo),
                            },
                        ],
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        rx = account.events.subscribe();
                        Event::Resync {
                            revision: account.revision,
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                };
                drop(account);
                return Ok(Some((event, (session, rx))));
            }
        },
    )))
}

#[tokio::main]
async fn main() {
    let todos = rspc::Prefix::new()
        .then(authorize)
        .router()
        .single_flight(true)
        .query("get", get)
        .query("list", list)
        .procedure("edit", mutation(edit).invalidates_all(list))
        .mutation("revoke", revoke)
        .subscription("watch", watch);
    let plan = Router::new().nest("todos", todos).compile().unwrap();
    rspc::Typescript::default()
        .export_manifest_to(
            concat!(env!("CARGO_MANIFEST_DIR"), "/live-bindings.ts"),
            &plan.contract().operation_manifest().unwrap(),
        )
        .unwrap();
    let (procedures, _) = plan.bind(Default::default());
    let accounts = [Account::new(), Account::new()];
    let app = Endpoint::new(procedures, move |()| accounts.clone())
        .single_flight(SingleFlight::new())
        .mount("/rspc");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}

#[tokio::test]
async fn lag_resubscribes_atomically_at_the_current_revision() {
    let account = Account::new();
    let events = watch(Session {
        account: account.clone(),
        guest: false,
    })
    .await
    .unwrap();
    tokio::pin!(events);
    // Overflow before even polling Ready, then commit again after resync.
    for revision in 1..=4 {
        let mut state = account.lock().await;
        state.revision = revision;
        state
            .events
            .send(Some(Commit {
                revision,
                todo: 1,
                nonce: String::new(),
            }))
            .unwrap();
        if revision == 3 {
            drop(state);
            assert!(matches!(
                events.next().await,
                Some(Ok(Event::Ready { revision: 0 }))
            ));
            assert!(matches!(
                events.next().await,
                Some(Ok(Event::Resync { revision: 3 }))
            ));
        }
    }
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Change { revision: 4, .. }))
    ));
}
