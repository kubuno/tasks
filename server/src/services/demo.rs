//! Demo mode (`KUBUNO_DEMO_MODE=1`, set by the core on a public demo instance).
//!
//! The tasks module makes no outbound connection of its own (CalDAV and iCalendar
//! are inbound only, attachments are uploads), so there is nothing to refuse. In
//! the demo, every user who has no task yet gets a few fictional ones on their
//! default board on first access ([`ensure_demo_tasks`], idempotent).

use std::{collections::HashSet, sync::Mutex};

use axum::{body::Body, extract::{Request, State}, middleware::Next, response::Response};
use chrono::{Duration, Utc};
use kubuno_db::params;
use uuid::Uuid;

use crate::{
    errors::Result,
    middleware::TasksUser,
    models::task::CreateTaskDto,
    services::{board_service::BoardService, stack_service::StackService, task_service::TaskService},
    state::AppState,
};

/// Users whose sample data was checked during this process lifetime.
static SEEDED: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);

/// Layer (placed behind authentication) preparing the sample data of the
/// signed-in user. A no-op outside the demo.
pub async fn demo_guard(State(state): State<AppState>, req: Request<Body>, next: Next) -> Response {
    if state.settings.demo_mode {
        if let Some(user) = req.extensions().get::<TasksUser>().cloned() {
            ensure_demo_tasks(&state, &user).await;
        }
    }
    next.run(req).await
}

/// Deterministic task id: two concurrent first accesses collide on the primary
/// key, so only one of them seeds.
fn demo_task_id(user_id: Uuid, index: u128) -> Uuid {
    Uuid::from_u128(user_id.as_u128() ^ (0x6b75_6275_6e6f_2d64_656d_6f2d_7461_0000 + index))
}

/// Creates the sample tasks of a user who has none. Failures are logged:
/// sample data must never block the task list.
pub async fn ensure_demo_tasks(state: &AppState, user: &TasksUser) {
    {
        let mut guard = match SEEDED.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !guard.get_or_insert_with(HashSet::new).insert(user.id) {
            return;
        }
    }
    if let Err(e) = seed(state, user).await {
        tracing::warn!(error = %e, user_id = %user.id, "Demo tasks not created");
    }
}

async fn seed(state: &AppState, user: &TasksUser) -> Result<()> {
    BoardService::ensure_default(user.id, &state.db).await?;
    let count_expr = state.db.backend().count_bigint("*");
    let n: i64 = state
        .db
        .fetch_scalar(
            &format!(
                "SELECT {count_expr} FROM tasks.tasks t JOIN tasks.boards b ON b.id = t.board_id \
                 WHERE b.owner_id = $1"
            ),
            params![user.id],
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Demo tasks lookup failed");
            e
        })?;
    if n > 0 {
        return Ok(());
    }
    let board_id: Option<Uuid> = state
        .db
        .fetch_optional_scalar(
            "SELECT id FROM tasks.boards WHERE owner_id = $1 AND is_default",
            params![user.id],
        )
        .await?;
    let Some(board_id) = board_id else { return Ok(()) };
    let mut stacks = StackService::list(board_id, user.id, &state.db).await?;
    stacks.sort_by_key(|s| s.sort_order);
    let instance = state.instance();
    let now = Utc::now();
    for (i, s) in SAMPLES.iter().enumerate() {
        let stack_id = stacks.get(s.column).or_else(|| stacks.first()).map(|st| st.id);
        let dto = CreateTaskDto {
            id: Some(demo_task_id(user.id, i as u128)),
            board_id,
            stack_id,
            parent_task_id: None,
            title: s.title.to_string(),
            description: s.description.map(str::to_string),
            status: Some(s.status.to_string()),
            priority: Some(s.priority),
            starred: Some(s.starred),
            percent_complete: Some(s.percent),
            due_at: s.due_days.map(|d| now + Duration::days(d)),
            start_at: None,
            all_day: Some(false),
            color: None,
            rrule: None,
            reminders: None,
            label_ids: None,
            assignee_ids: None,
            linked_event_id: None,
        };
        if let Err(e) = TaskService::create(user.id, dto, &instance, &state.db).await {
            tracing::warn!(error = %e, title = s.title, "Demo task not created");
        }
    }
    tracing::info!(user_id = %user.id, "Demo tasks created");
    Ok(())
}

struct Sample {
    /// Index of the board column (0 = to do, 1 = in progress, 2 = done).
    column: usize,
    title: &'static str,
    description: Option<&'static str>,
    status: &'static str,
    priority: i16,
    percent: i16,
    starred: bool,
    due_days: Option<i64>,
}

const SAMPLES: &[Sample] = &[
    Sample { column: 0, title: "Préparer la présentation du projet", description: Some("Exemple de tâche : plan en trois parties."), status: "open", priority: 1, percent: 0, starred: true, due_days: Some(3) },
    Sample { column: 0, title: "Réserver la salle pour le point d'équipe", description: None, status: "open", priority: 5, percent: 0, starred: false, due_days: Some(1) },
    Sample { column: 0, title: "Écrire le compte rendu de la réunion", description: None, status: "open", priority: 5, percent: 0, starred: false, due_days: Some(7) },
    Sample { column: 1, title: "Relire la documentation utilisateur", description: Some("Vérifier les captures d'écran."), status: "in_progress", priority: 3, percent: 40, starred: false, due_days: Some(5) },
    Sample { column: 1, title: "Répondre à Marion (example.com)", description: None, status: "in_progress", priority: 5, percent: 20, starred: false, due_days: None },
    Sample { column: 2, title: "Mettre à jour le tableau de suivi", description: None, status: "done", priority: 5, percent: 100, starred: false, due_days: Some(-2) },
    Sample { column: 2, title: "Commander les fournitures", description: Some("Livraison fictive."), status: "done", priority: 9, percent: 100, starred: false, due_days: Some(-4) },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_ids_are_stable_and_distinct() {
        let u = Uuid::new_v4();
        assert_eq!(demo_task_id(u, 0), demo_task_id(u, 0));
        assert_ne!(demo_task_id(u, 0), demo_task_id(u, 1));
        assert_ne!(demo_task_id(u, 0), demo_task_id(Uuid::new_v4(), 0));
    }

    #[test]
    fn samples_are_valid() {
        for s in SAMPLES {
            assert!(!s.title.is_empty() && s.title.len() <= 500);
            assert!((0..=9).contains(&s.priority));
            assert!((0..=100).contains(&s.percent));
            assert!(["open", "in_progress", "done", "cancelled"].contains(&s.status));
            assert!(s.column <= 2);
        }
    }
}
