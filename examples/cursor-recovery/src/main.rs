use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
};

use rspc::{ContextHeader, ContextHeaderError};
use tokio::{net::TcpListener, sync::watch};
use uuid::Uuid;

#[derive(Clone, serde::Serialize, specta::Type)]
struct Counter {
    value: u32,
    cursor: String,
}

impl Counter {
    fn new(value: u32) -> Self {
        Self {
            value,
            cursor: Uuid::new_v4().to_string(),
        }
    }
}

#[derive(serde::Deserialize, specta::Type)]
struct Watch {
    room: String,
    after: String,
}

#[derive(Debug, serde::Serialize, specta::Type)]
enum ResumeError {
    Expired,
}

impl rspc::Error for ResumeError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }
}

// One watermark before the oldest replayable event, plus two events.
// The last entry is also the snapshot. A single watch lock covers both.
const RETENTION: usize = 2;
struct Log(VecDeque<Counter>);

impl Log {
    fn latest(&self) -> Counter {
        self.0.back().unwrap().clone()
    }

    fn increment(&mut self) {
        self.0.push_back(Counter::new(self.latest().value + 1));
        if self.0.len() > RETENTION + 1 {
            self.0.pop_front();
        }
    }

    fn next(&self, after: &str) -> Result<Option<Counter>, ResumeError> {
        // Look up only in this viewer's room. Foreign, unknown and evicted
        // cursors all require a new snapshot without revealing their origin.
        let index = self
            .0
            .iter()
            .position(|v| v.cursor == after)
            .ok_or(ResumeError::Expired)?;
        Ok(self.0.get(index + 1).cloned())
    }
}

struct Viewer(String);

impl ContextHeader for Viewer {
    const KEY: &'static str = "auth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        // Demo only. A real application would verify the token and use its subject.
        match raw
            .strip_prefix("Bearer ")
            .and_then(|token| token.split_once(':'))
        {
            Some((viewer, revision)) if !viewer.is_empty() && !revision.is_empty() => {
                Ok(Self(viewer.into()))
            }
            _ => Err(ContextHeaderError::unauthorized("invalid demo token")),
        }
    }
}

type Rooms = Arc<Mutex<HashMap<(String, String), watch::Sender<Log>>>>;
struct Session(Rooms, Viewer);

async fn session(rooms: Rooms, viewer: Viewer) -> Result<Session, Infallible> {
    Ok(Session(rooms, viewer))
}

impl Session {
    fn room(self, room: String) -> watch::Sender<Log> {
        let Session(rooms, Viewer(viewer)) = self;
        let mut rooms = rooms.lock().unwrap();
        rooms
            .entry((viewer, room))
            .or_insert_with(|| watch::channel(Log(VecDeque::from([Counter::new(0)]))).0)
            .clone()
    }
}

async fn snapshot(session: Session, room: String) -> Result<Counter, Infallible> {
    Ok(session.room(room).borrow().latest())
}

async fn increment(session: Session, room: String) -> Result<(), Infallible> {
    session.room(room).send_modify(Log::increment);
    Ok(())
}

async fn watch(
    session: Session,
    input: Watch,
) -> Result<impl futures_core::Stream<Item = Result<Counter, ResumeError>>, ResumeError> {
    let Watch { room, mut after } = input;
    let mut log = session.room(room).subscribe();
    Ok(async_stream::try_stream! {
        loop {
            // Mark this exact version seen while reading. Writes between the
            // read and changed() wake us immediately. Never hold a lock over yield.
            let next = log.borrow_and_update().next(&after);
            if let Some(event) = next? {
                after = event.cursor.clone();
                yield event;
            } else if log.changed().await.is_err() {
                break;
            }
        }
    })
}

#[tokio::main]
async fn main() {
    let (procedures, types) = rspc::Prefix::new()
        .then(session)
        .query("snapshot", snapshot)
        .mutation("increment", increment)
        .subscription("watch", watch)
        .build()
        .unwrap();
    rspc::Typescript::default()
        .export_to(concat!(env!("CARGO_MANIFEST_DIR"), "/bindings.ts"), &types)
        .unwrap();

    let rooms = Rooms::default();
    let app = rspc_axum::endpoint("/rspc", procedures, move |()| rooms.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("http://{}/rspc", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}
