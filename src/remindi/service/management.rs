//! Web-only management. The browser submits the exact versions it confirmed.
use super::*;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagementRequest {
    action: Action,
    idempotency_key: String,
    project_id: Option<String>,
    #[serde(default)]
    items: Vec<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    projects: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize, PartialEq, Copy, Clone)]
#[serde(rename_all = "snake_case")]
enum Action {
    CreateProject,
    DeleteProject,
    DeleteAllProjects,
    Delete,
    RemoveAll,
    Reset,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    id: Uuid,
    version: u64,
}

fn sql(error: sqlx::Error) -> ServiceError {
    map_repository(error.into())
}

const PROJECT_LIST: &str = "SELECT project_id FROM projects WHERE owner_id=? ORDER BY project_id COLLATE NOCASE, project_id";

impl RemindiService {
    pub(crate) async fn projects(&self) -> Result<Vec<String>, ServiceError> {
        let mut connection = self.database.connection().await.map_err(map_database)?;
        sqlx::query_scalar(PROJECT_LIST)
            .bind(&self.owner_id)
            .fetch_all(connection.as_mut())
            .await
            .map_err(sql)
    }

    pub(crate) async fn manage(
        &self,
        actor: &Actor,
        request: ManagementRequest,
    ) -> Result<usize, ServiceError> {
        const TOOL: &str = "webui_manage";
        validate_actor(actor)?;
        validate_idempotency_key(&request.idempotency_key)?;
        let hash = request_hash(&request)?;
        let mut tx = self
            .database
            .begin_immediate()
            .await
            .map_err(map_database)?;
        let conn = tx.as_mut();
        if let Some(record) =
            RemindiRepository::idempotency(conn, &actor.actor_id, TOOL, &request.idempotency_key)
                .await
                .map_err(map_repository)?
        {
            if record.request_hash != hash {
                return Err(ServiceError::IdempotencyKeyReused);
            }
            return serde_json::from_str(&record.response_json).map_err(|_| ServiceError::Internal);
        }
        let count = request.items.len();
        let project = request
            .project_id
            .map(|p| required_text(p, 512))
            .transpose()?;
        let action = request.action;
        if action == Action::DeleteAllProjects {
            // Empty projects have no reminder versions, so check their names under the same lock.
            let actual: Vec<String> = sqlx::query_scalar(PROJECT_LIST)
                .bind(&self.owner_id)
                .fetch_all(&mut *conn)
                .await
                .map_err(sql)?;
            if actual.is_empty() || request.projects.as_ref() != Some(&actual) {
                return Err(ServiceError::InvalidState);
            }
        } else if request.projects.is_some() {
            return Err(ServiceError::Validation);
        }
        match (action, project.as_deref()) {
            (Action::CreateProject, Some(name)) if count == 0 => {
                let inserted =
                    sqlx::query("INSERT INTO projects VALUES (?,?) ON CONFLICT DO NOTHING")
                        .bind(&self.owner_id)
                        .bind(name)
                        .execute(&mut *conn)
                        .await
                        .map_err(sql)?;
                if inserted.rows_affected() == 0 {
                    return Err(ServiceError::InvalidState);
                }
            }
            (Action::DeleteProject, Some(_))
            | (Action::RemoveAll | Action::DeleteAllProjects, None) => {
                // A newly arrived reminder must never be swept into an older confirmation.
                let actual:i64=sqlx::query_scalar("SELECT COUNT(*) FROM remindi WHERE owner_id=? AND removed_at IS NULL AND (? IS NULL OR project_id=?)")
                    .bind(&self.owner_id).bind(&project).bind(&project).fetch_one(&mut *conn).await.map_err(sql)?;
                if usize::try_from(actual) != Ok(count) {
                    return Err(ServiceError::InvalidState);
                }
            }
            (Action::Reset | Action::Delete, None) if count > 0 => {}
            _ => return Err(ServiceError::Validation),
        }
        let now = self.clock.now();
        let mut seen = std::collections::HashSet::new();
        for target in request.items {
            if !seen.insert(target.id) {
                return Err(ServiceError::Validation);
            }
            let mut item = RemindiRepository::find(conn, &self.owner_id, target.id)
                .await
                .map_err(map_repository)?
                .ok_or(ServiceError::NotFound)?;
            if item.version != target.version {
                return Err(ServiceError::VersionConflict {
                    current_version: item.version,
                });
            }
            if project.as_ref().is_some_and(|p| p != &item.project_id) {
                return Err(ServiceError::Validation);
            }
            let restart = action == Action::Reset;
            // Completion evidence belongs to a terminal row. Keep it intact and link a fresh run.
            let successor =
                (restart && item.state == RemindiState::Completed).then(|| self.ids.next_id());
            let remove = !restart || successor.is_some();
            let event_type = if !remove {
                restart_schedule(&mut item, now)?;
                EventType::Updated
            } else if item.state.is_active() {
                item.cancel("Removed from reminders", now)
                    .map_err(map_domain)?
            } else {
                item.version += 1;
                item.updated_at = now;
                EventType::Updated
            };
            if !RemindiRepository::update_cas(conn, &item, target.version)
                .await
                .map_err(map_repository)?
            {
                return Err(ServiceError::NotFound);
            }
            if remove {
                sqlx::query("UPDATE remindi SET removed_at=updated_at WHERE id=? AND owner_id=?")
                    .bind(item.id.to_string())
                    .bind(&self.owner_id)
                    .execute(&mut *conn)
                    .await
                    .map_err(sql)?;
            }
            self.append_event(conn,EventAppend{actor,item:&item,event_type,prior_version:Some(target.version),new_version:Some(item.version),
                details:json!({"action":action,"reason":if restart {"Restarted saved trigger"}else{"Removed from reminders"},"successor":successor})}).await?;
            if let Some(id) = successor {
                let prior = item.id;
                restart_schedule(&mut item, now)?;
                item.id = id;
                item.created_at = now;
                item.version = 1;
                RemindiRepository::insert(conn, &item)
                    .await
                    .map_err(map_repository)?;
                sqlx::query("INSERT INTO remindi_links SELECT ?,link_type,link_value,created_at FROM remindi_links WHERE remindi_id=?")
                    .bind(id.to_string()).bind(prior.to_string()).execute(&mut *conn).await.map_err(sql)?;
                self.append_event(
                    conn,
                    EventAppend {
                        actor,
                        item: &item,
                        event_type: EventType::Created,
                        prior_version: None,
                        new_version: Some(1),
                        details: json!({"reset_from":prior}),
                    },
                )
                .await?;
            }
        }
        if action == Action::DeleteAllProjects {
            sqlx::query("DELETE FROM projects WHERE owner_id=?")
                .bind(&self.owner_id)
                .execute(&mut *conn)
                .await
                .map_err(sql)?;
        } else if action == Action::DeleteProject {
            let result = sqlx::query("DELETE FROM projects WHERE owner_id=? AND project_id=?")
                .bind(&self.owner_id)
                .bind(project)
                .execute(&mut *conn)
                .await
                .map_err(sql)?;
            if result.rows_affected() != 1 {
                return Err(ServiceError::NotFound);
            }
        }
        RemindiRepository::insert_idempotency(
            conn,
            NewIdempotency {
                actor_id: &actor.actor_id,
                tool_name: TOOL,
                key: &request.idempotency_key,
                request_hash: &hash,
                response_json: &count.to_string(),
                remindi_id: None,
                created_at: now,
                expires_at: now + IDEMPOTENCY_RETENTION,
            },
        )
        .await
        .map_err(map_repository)?;
        tx.commit().await.map_err(map_database)?;
        Ok(count)
    }
}

fn restart_schedule(item: &mut Remindi, now: OffsetDateTime) -> Result<(), ServiceError> {
    item.state = RemindiState::Scheduled;
    item.next_fire_at = initial_next_fire_at(&item.trigger, now)?;
    item.original_next_fire_at = item.next_fire_at;
    item.next_evaluation_at = initial_next_evaluation_at(&item.trigger, now);
    item.due_since = None;
    item.clear_snooze();
    item.snooze_count = 0;
    item.occurrence_no = 1;
    item.last_checked_at = None;
    item.last_condition_status = None;
    item.last_condition_detail = None;
    item.completed_at = None;
    item.cancelled_at = None;
    item.updated_at = now;
    item.version += 1;
    Ok(())
}
