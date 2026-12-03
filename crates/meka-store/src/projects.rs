//! The `projects` table: every project a session can be on, each a memory tier beside the global
//! one.
//!
//! A project is a row and nothing else, created by `meka project add` or `POST /v1/projects`, so
//! every door handed a name from outside asks [`Store::require_project`] before a row records it:
//! a typo is refused with the names that exist rather than opening an empty tier. A rename moves
//! the row and every session and memory on it in one transaction, and a removal refuses while any
//! still names it.

use meka_base::error::{MekaError, Result};

use super::{
    Store,
    sessions::{spawned_session_sql, whole_session_sql},
};

/// A project as the store holds it, with what is on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecord {
    pub name: String,
    /// RFC 3339, when the project was added.
    pub created_at: String,
    /// Memories in the project's tier.
    pub memories: u64,
    /// Root sessions on the project. A sub-agent's row carries the project its parent was on,
    /// and counting it would list a project as busier than the sessions a person can resume.
    pub sessions: u64,
}

/// What a rename did: the project under its new name, and how many sessions, sub-agents
/// included, and memories followed it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedProject {
    pub(crate) project: ProjectRecord,
    /// The sessions that followed the name, for a host to announce each as its row now reads.
    pub sessions: Vec<uuid::Uuid>,
    pub(crate) memories_moved: u64,
}

/// What a door decided inside its transaction.
///
/// A refusal is returned rather than raised so the closure's `rusqlite` errors keep their type;
/// the transaction is dropped uncommitted on that path, which is what makes "refused" mean
/// "nothing moved".
pub(super) enum Decided<T> {
    Done(T),
    Refused(MekaError),
}

impl<T> Decided<T> {
    pub(super) fn into_result(self) -> Result<T> {
        match self {
            Decided::Done(value) => Ok(value),
            Decided::Refused(refusal) => Err(refusal),
        }
    }
}

/// The names in `connection`'s `projects` table, sorted.
fn names_in(connection: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare("SELECT name FROM projects ORDER BY name ASC")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// The projects in `connection` with their counts, sorted by name: every one, or the one `name`
/// names. A writer reads its own row through this inside its transaction, so what it answers is
/// what it committed.
fn records_in(
    connection: &rusqlite::Connection,
    name: Option<&str>,
) -> rusqlite::Result<Vec<ProjectRecord>> {
    let mut statement = connection.prepare(&format!(
        "SELECT p.name, p.created_at,
                (SELECT COUNT(*) FROM memories m WHERE m.project = p.name),
                (SELECT COUNT(*) FROM sessions s
                  WHERE s.project = p.name AND NOT {} AND {})
         FROM projects p
         WHERE ?1 IS NULL OR p.name = ?1
         ORDER BY p.name ASC",
        spawned_session_sql("s."),
        whole_session_sql("s.")
    ))?;
    let rows = statement.query_map(rusqlite::params![name], |row| {
        Ok(ProjectRecord {
            name: row.get(0)?,
            created_at: row.get(1)?,
            memories: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            sessions: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        })
    })?;
    rows.collect()
}

/// The refusal of `name` when no project in `connection` has it, naming the ones that do; none when
/// one has it. The one question of whether a project exists, asked inside a writer's own
/// transaction where it has one, so the answer holds for what it writes.
pub(super) fn unknown_project(
    connection: &rusqlite::Connection,
    name: &str,
) -> rusqlite::Result<Option<MekaError>> {
    let known = names_in(connection)?;
    if known.iter().any(|existing| existing == name) {
        return Ok(None);
    }
    Ok(Some(MekaError::UnknownProject {
        name: name.to_string(),
        known,
    }))
}

/// The existing name `name` would collide with, exact or under case folding, if any. Names are
/// compared exactly wherever a row records one, so two that a listing cannot tell apart are
/// refused at the door. `except` is a rename's own name, which it may keep in another case.
fn name_taken_by(
    connection: &rusqlite::Connection,
    name: &str,
    except: Option<&str>,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    connection
        .query_row(
            "SELECT name FROM projects WHERE name = ?1 COLLATE NOCASE AND name != ?2",
            rusqlite::params![name, except.unwrap_or_default()],
            |row| row.get::<_, String>(0),
        )
        .optional()
}

/// The refusal for a name [`name_taken_by`] found.
fn taken(name: &str, by: &str) -> MekaError {
    MekaError::Usage(if by == name {
        format!("a project named '{name}' already exists")
    } else {
        format!("a project named '{by}' already exists, and names differ only by case")
    })
}

impl Store {
    /// Add a project and answer its row. Refuses a name the entry rule refuses, one that exists,
    /// and one that differs from an existing name only by case.
    pub async fn add_project(&self, name: &str) -> Result<ProjectRecord> {
        meka_base::entry::validate_entry_name(name, "project").map_err(MekaError::Usage)?;
        let name = name.to_string();
        let created_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Some(by) = name_taken_by(&transaction, &name, None)? {
                    return Ok(Decided::Refused(taken(&name, &by)));
                }
                transaction.execute(
                    "INSERT INTO projects (name, created_at) VALUES (?1, ?2)",
                    rusqlite::params![name, created_at],
                )?;
                transaction.commit()?;
                Ok(Decided::Done(ProjectRecord {
                    name,
                    created_at,
                    memories: 0,
                    sessions: 0,
                }))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to add a project: {error}")))?
            .into_result()
    }

    /// Every project, sorted by name, with how many memories and root sessions are on each.
    pub async fn list_projects(&self) -> Result<Vec<ProjectRecord>> {
        self.connection
            .call(|connection| records_in(connection, None))
            .await
            .map_err(|error| MekaError::Database(format!("failed to list projects: {error}")))
    }

    /// Every project name, sorted: what a picker offers and a refusal names.
    pub async fn project_names(&self) -> Result<Vec<String>> {
        self.connection
            .call(|connection| names_in(connection))
            .await
            .map_err(|error| MekaError::Database(format!("failed to list projects: {error}")))
    }

    /// Refuse `name` unless a project has it, naming the ones that do exist. Asked by every door
    /// that takes a project name from outside before any row records it.
    pub async fn require_project(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        let refusal = self
            .connection
            .call(move |connection| unknown_project(connection, &name))
            .await
            .map_err(|error| MekaError::Database(format!("failed to list projects: {error}")))?;
        match refusal {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Rename a project, moving every session and memory on it, and answer the row under its new
    /// name with how many of each moved.
    ///
    /// One transaction over the three tables, so a crash cannot leave the sessions on one name
    /// and their memories on another, which no door could then bring back together.
    pub async fn rename_project(&self, name: &str, new_name: &str) -> Result<RenamedProject> {
        meka_base::entry::validate_entry_name(new_name, "project").map_err(MekaError::Usage)?;
        let name = name.to_string();
        let new_name = new_name.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Some(refusal) = unknown_project(&transaction, &name)? {
                    return Ok(Decided::Refused(refusal));
                }
                if let Some(by) = name_taken_by(&transaction, &new_name, Some(&name))? {
                    return Ok(Decided::Refused(taken(&new_name, &by)));
                }
                transaction.execute(
                    "UPDATE projects SET name = ?2 WHERE name = ?1",
                    rusqlite::params![name, new_name],
                )?;
                let sessions = transaction
                    .prepare("UPDATE sessions SET project = ?2 WHERE project = ?1 RETURNING id")?
                    .query_map(rusqlite::params![name, new_name], |row| {
                        let id: String = row.get(0)?;
                        uuid::Uuid::parse_str(&id).map_err(|error| {
                            rusqlite::Error::InvalidParameterName(error.to_string())
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<uuid::Uuid>>>()?;
                let memories = transaction.execute(
                    "UPDATE memories SET project = ?2 WHERE project = ?1",
                    rusqlite::params![name, new_name],
                )?;
                let project = records_in(&transaction, Some(&new_name))?
                    .pop()
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                transaction.commit()?;
                Ok(Decided::Done(RenamedProject {
                    project,
                    sessions,
                    memories_moved: memories as u64,
                }))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to rename a project: {error}")))?
            .into_result()
    }

    /// Remove a project, refusing with the counts while any memory or root session is on it; a
    /// sub-agent's row that still names it is left on none.
    pub async fn remove_project(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Some(refusal) = unknown_project(&transaction, &name)? {
                    return Ok(Decided::Refused(refusal));
                }
                let memories: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM memories WHERE project = ?1",
                    rusqlite::params![name],
                    |row| row.get(0),
                )?;
                let sessions: i64 = transaction.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM sessions WHERE project = ?1 AND NOT {} AND {}",
                        spawned_session_sql(""),
                        whole_session_sql("")
                    ),
                    rusqlite::params![name],
                    |row| row.get(0),
                )?;
                if memories + sessions > 0 {
                    return Ok(Decided::Refused(MekaError::Usage(format!(
                        "project '{name}' has {} and {}; move or remove them first",
                        meka_base::text::counted(memories.max(0) as u64, "memory", "memories"),
                        meka_base::text::counted(sessions.max(0) as u64, "session", "sessions"),
                    ))));
                }
                // A sub-agent's row records the project it last ran under, which its root may
                // have left since, and a copy still being written is counted by nothing; with the
                // project gone, each row says none rather than naming one this store no longer
                // has, which an export of the tree could not import.
                transaction.execute(
                    &format!(
                        "UPDATE sessions SET project = '' WHERE project = ?1 AND ({} OR NOT {})",
                        spawned_session_sql(""),
                        whole_session_sql("")
                    ),
                    rusqlite::params![name],
                )?;
                transaction.execute("DELETE FROM projects WHERE name = ?1", rusqlite::params![
                    name
                ])?;
                transaction.commit()?;
                Ok(Decided::Done(()))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to remove a project: {error}")))?
            .into_result()
    }
}

#[cfg(test)]
mod tests;
