use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub struct Target {
    pub project: String,
    pub session: String,
    pub fallback: Option<String>,
    pub endpoint: String,
}

impl Target {
    pub fn new(project: &str, session: &str) -> Self {
        Self {
            project: project.into(),
            session: session.into(),
            fallback: None,
            endpoint: String::new(),
        }
    }
    fn key(&self) -> String {
        serde_json::json!([self.endpoint, self.project, self.session]).to_string()
    }
}

#[derive(Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub occurrence: u64,
    pub deadline: i64,
    pub task_id: Option<String>,
    pub message: String,
    pub instructions: Option<String>,
}

pub struct Scan {
    pub due: Vec<Delivery>,
    pub delay_ms: u64,
}

pub fn scan(target: &Target, page: &Value, now: i64) -> Result<Scan, String> {
    let mut result = Scan {
        due: Vec::new(),
        delay_ms: 10_000,
    };
    for item in page["items"].as_array().ok_or("invalid reminder page")? {
        if item["project_id"] != target.project {
            continue;
        }
        let session = match &item["source_session_id"] {
            Value::Null => target.fallback.as_deref(),
            Value::String(s) => Some(s.as_str()),
            _ => return Err("invalid session".into()),
        };
        if session != Some(target.session.as_str()) || target.session.is_empty() {
            continue;
        }
        let fire = match item["state"].as_str() {
            Some("snoozed") => &item["snooze_until"],
            Some("scheduled" | "due" | "overdue") => &item["next_fire_at"],
            _ => continue,
        };
        if fire.is_null() {
            continue;
        }
        let deadline =
            chrono::DateTime::parse_from_rfc3339(fire.as_str().ok_or("invalid deadline")?)
                .map_err(|_| "invalid deadline")?
                .timestamp_millis();
        if deadline > now {
            result.delay_ms = result.delay_ms.min((deadline - now) as u64);
            continue;
        }
        result.due.push(Delivery {
            id: item["id"].as_str().ok_or("invalid reminder id")?.to_owned(),
            occurrence: item["occurrence_no"].as_u64().ok_or("invalid occurrence")?,
            deadline,
            message: item["message"]
                .as_str()
                .ok_or("missing message")?
                .to_owned(),
            instructions: item["instructions"].as_str().map(str::to_owned),
            task_id: item["task_id"].as_str().map(str::to_owned),
        });
    }
    Ok(result)
}

pub struct Inbox(Connection);

impl Inbox {
    pub fn open(path: &Path) -> Result<Self, String> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if path.is_symlink() {
            return Err("invalid inbox path".into());
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        let db = Connection::open(path).map_err(|e| e.to_string())?;
        db.busy_timeout(std::time::Duration::from_secs(2))
            .map_err(|e| e.to_string())?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS receipts(scope TEXT, id TEXT, channel TEXT, occurrence INTEGER, deadline INTEGER, PRIMARY KEY(scope,id,channel));
            CREATE TABLE IF NOT EXISTS due(scope TEXT PRIMARY KEY, snapshot TEXT NOT NULL);").map_err(|e|e.to_string())?;
        Ok(Self(db))
    }

    pub fn deliver<'a>(
        &self,
        target: &Target,
        due: &'a [Delivery],
        channel: &str,
    ) -> Result<Vec<&'a Delivery>, String> {
        let key = target.key();
        let tx = self.0.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR REPLACE INTO due VALUES (?1,?2)",
            params![key, serde_json::to_string(due).map_err(|e| e.to_string())?],
        )
        .map_err(|e| e.to_string())?;
        let mut fresh = Vec::new();
        for item in due {
            if channel == "prompt" && fresh.len() == 8 {
                break;
            }
            let changed=tx.execute("INSERT INTO receipts VALUES (?1,?2,?3,?4,?5)
                ON CONFLICT(scope,id,channel) DO UPDATE SET occurrence=excluded.occurrence,deadline=excluded.deadline
                WHERE occurrence!=excluded.occurrence OR deadline!=excluded.deadline",
                params![key,item.id,channel,i64::try_from(item.occurrence).map_err(|_|"invalid occurrence")?,item.deadline]).map_err(|e|e.to_string())?;
            if changed == 1 {
                fresh.push(item);
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(fresh)
    }
}
