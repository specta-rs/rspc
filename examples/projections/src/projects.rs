use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use rspc::Router;
use serde::{Deserialize, Serialize};
use specta::Type;

// Storage rows never enter the router's type graph.
struct Project {
    id: u32,
    team_id: u32,
    name: &'static str,
    notes_key: &'static str,
}

#[derive(Debug, Serialize, Deserialize, Type)]
#[specta(inline)]
pub struct ProjectSummary {
    pub id: u32,
    #[serde(rename = "projectName")]
    pub name: String,
}

impl From<&Project> for ProjectSummary {
    fn from(row: &Project) -> Self {
        Self {
            id: row.id,
            name: row.name.to_owned(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Type)]
pub struct ProjectDetail {
    #[serde(flatten)]
    pub summary: ProjectSummary,
    pub notes: String,
}

#[derive(Clone)]
pub struct Context {
    team_id: u32,
    can_read_notes: bool,
    notes: Arc<Notes>,
}

struct Notes {
    by_key: HashMap<&'static str, &'static str>,
    reads: AtomicUsize,
}

impl Context {
    fn authorized_notes(&self) -> Result<&Notes, String> {
        if !self.can_read_notes {
            return Err("Forbidden".into());
        }
        Ok(&self.notes)
    }

    fn visible_projects(&self) -> impl Iterator<Item = &Project> {
        PROJECTS.iter().filter(|row| row.team_id == self.team_id)
    }

    fn project(&self, id: u32) -> Result<&Project, String> {
        self.visible_projects()
            .find(|row| row.id == id)
            .ok_or_else(|| "Not found".into())
    }

    pub fn note_reads(&self) -> usize {
        self.notes.reads.load(Ordering::Relaxed)
    }
}

impl Notes {
    fn load_detail(&self, row: &Project) -> Result<ProjectDetail, String> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let notes = self.by_key.get(row.notes_key).ok_or("Missing notes")?;
        Ok(ProjectDetail {
            summary: row.into(),
            notes: (*notes).to_owned(),
        })
    }
}

pub async fn summary(ctx: Context, id: u32) -> Result<ProjectSummary, String> {
    Ok(ctx.project(id)?.into())
}

pub async fn summaries(ctx: Context) -> Result<Vec<ProjectSummary>, String> {
    Ok(ctx.visible_projects().map(ProjectSummary::from).collect())
}

pub async fn detail(ctx: Context, id: u32) -> Result<ProjectDetail, String> {
    ctx.authorized_notes()?.load_detail(ctx.project(id)?)
}

pub async fn details(ctx: Context) -> Result<Vec<ProjectDetail>, String> {
    let notes = ctx.authorized_notes()?;
    ctx.visible_projects()
        .map(|row| notes.load_detail(row))
        .collect()
}

pub fn router() -> Router<Context> {
    Router::new()
        .query("summary", summary)
        .query("summaries", summaries)
        .query("detail", detail)
        .query("details", details)
}

const PROJECTS: &[Project] = &[
    Project {
        id: 1,
        team_id: 7,
        name: "Library",
        notes_key: "lib",
    },
    Project {
        id: 2,
        team_id: 8,
        name: "Market",
        notes_key: "mkt",
    },
    Project {
        id: 3,
        team_id: 7,
        name: "Park",
        notes_key: "pk",
    },
];

impl Context {
    pub fn sample(team_id: u32, can_read_notes: bool) -> Self {
        Self {
            team_id,
            can_read_notes,
            notes: Arc::new(Notes {
                by_key: HashMap::from([
                    ("lib", "Order the new shelves."),
                    ("mkt", "Review lease terms."),
                    ("pk", "Confirm the planting schedule."),
                ]),
                reads: AtomicUsize::new(0),
            }),
        }
    }
}
