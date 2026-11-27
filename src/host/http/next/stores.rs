//! The stores on the runtime: skills, memories, the standing instructions and the projects, each
//! one call on the runtime's door for it.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use meka_base::{error::MekaError, skills::SkillWrite};

use super::{installation::refusal, state::ServeState};
use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        handlers::stores::{
            InstructionsResponse, MemoryListQuery, MemoryListResponse, MemoryLookupQuery,
            ProjectNameRequest, ProjectsResponse, WriteInstructionsRequest, WriteMemoryRequest,
            WriteSkillRequest, memory_failure, not_found, project_refusal, store_disabled,
        },
        scope,
    },
    runtime::apply::InstallationEdit,
    view::{MemoryDetail, ProjectView, SkillDetail},
};

pub(crate) async fn get_skill(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SkillsRead>,
    Path(name): Path<String>,
) -> Result<Json<SkillDetail>, ProblemDetail> {
    let skills = state.runtime.skills();
    // The door reaches the store whatever `[skills].enabled` says; this API offers no skill while
    // it is off, as no session's agent is offered one.
    if !skills.is_enabled() {
        return Err(not_found("skill", &name));
    }
    let sourced = skills
        .source(&name)
        .await
        .map_err(refusal(&state, "failed to read skill body"))?;
    Ok(Json(SkillDetail::new(&sourced.skill, Some(sourced.text))))
}

pub(crate) async fn put_skill(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SkillsWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<SkillDetail>, ProblemDetail> {
    let body: WriteSkillRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("skill", error))?;
    let skills = state.runtime.skills();
    if !skills.is_enabled() {
        return Err(store_disabled("skills"));
    }
    let saved = skills
        .write(SkillWrite::Fields {
            name: name.clone(),
            description: Some(body.description),
            priority: body.priority,
            body: body.body,
            author: body.author,
        })
        .await
        .map_err(|error| skill_refusal(&state, "write", "failed to write the skill", error))?;
    tracing::info!("wrote skill '{name}' via HTTP");
    // The skill as its file parses back, so the answer reports what is on disk, the `author` a
    // skill that had one kept included.
    Ok(Json(SkillDetail::new(&saved.written.skill, None)))
}

pub(crate) async fn delete_skill(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SkillsWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    let skills = state.runtime.skills();
    if !skills.is_enabled() {
        return Err(store_disabled("skills"));
    }
    skills
        .delete(&name)
        .await
        .map_err(|error| skill_refusal(&state, "delete", "failed to delete the skill", error))?;
    tracing::info!("deleted skill '{name}' via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

/// A skill door's refusal on the wire, the location of a skill in a read-only root said in the
/// log alone: the caller holds a token, not the machine, and the path is the operator's.
fn skill_refusal(
    state: &ServeState,
    verb: &str,
    context: &'static str,
    error: MekaError,
) -> ProblemDetail {
    if let MekaError::SkillInReadOnlyRoot {
        name, source_dir, ..
    } = &error
    {
        tracing::warn!(
            "refusing to {verb} skill '{name}' through HTTP: it lives at {path}",
            path = source_dir.display()
        );
    }
    refusal(state, context)(error)
}

/// A memory door's error on the wire: a refusal of what was asked in its own words, a fault of
/// the store as the sanitized 500.
fn memory_problem(state: &ServeState, error: MekaError) -> ProblemDetail {
    if error.kind() == ErrorKind::Internal {
        return memory_failure(error);
    }
    ProblemDetail::for_error(&error, state.config.relay_provider_errors)
}

pub(crate) async fn list_memories(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryRead>,
    Query(query): Query<MemoryListQuery>,
) -> Result<Json<MemoryListResponse>, ProblemDetail> {
    let filter = query.filter()?;
    let memories = state.runtime.memories();
    let memories = match query.words() {
        None => memories
            .list(&filter)
            .await
            .map_err(|error| memory_problem(&state, error))?
            .iter()
            .map(|memory| MemoryDetail::new(memory, None))
            .collect(),
        Some(words) => memories
            .search(&words, &filter, query.limit())
            .await
            .map_err(|error| memory_problem(&state, error))?
            .into_iter()
            .map(|found| MemoryDetail {
                excerpt: Some(found.excerpt),
                ..MemoryDetail::new(&found.memory, None)
            })
            .collect(),
    };
    Ok(Json(MemoryListResponse { memories }))
}

pub(crate) async fn get_memory(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryRead>,
    Path(name): Path<String>,
    Query(query): Query<MemoryLookupQuery>,
) -> Result<Json<MemoryDetail>, ProblemDetail> {
    let shown = state
        .runtime
        .memories()
        .show(&name, &query.view())
        .await
        .map_err(|error| memory_problem(&state, error))?;
    let body = shown.memory.body.clone().unwrap_or_default();
    Ok(Json(MemoryDetail {
        referenced_by: Some(shown.referenced_by),
        ..MemoryDetail::new(&shown.memory, Some(body))
    }))
}

pub(crate) async fn put_memory(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<MemoryDetail>, ProblemDetail> {
    let body: WriteMemoryRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("memory", error))?;
    let written = state
        .runtime
        .memories()
        .write(body.into_write(name.clone()))
        .await
        .map_err(|error| memory_problem(&state, error))?;
    tracing::info!("wrote memory '{name}' via HTTP");
    Ok(Json(MemoryDetail::new(&written, None)))
}

pub(crate) async fn delete_memory(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryWrite>,
    Path(name): Path<String>,
    Query(query): Query<MemoryLookupQuery>,
) -> Result<StatusCode, ProblemDetail> {
    state
        .runtime
        .memories()
        .delete(&name, &query.view())
        .await
        .map_err(|error| memory_problem(&state, error))?;
    tracing::info!("deleted memory '{name}' via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn instructions(
    State(state): State<ServeState>,
    scoped: scope::Scoped<scope::SessionsRead>,
) -> Json<InstructionsResponse> {
    let shows_paths =
        scoped.principal.has_scope("config:r") || scoped.principal.has_scope("config:w");
    let served = state.runtime.installation().instructions();
    Json(InstructionsResponse::new(
        served.found,
        served.written_to,
        shows_paths,
    ))
}

pub(crate) async fn put_instructions(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    raw_body: Bytes,
) -> Result<Json<InstructionsResponse>, ProblemDetail> {
    let body: WriteInstructionsRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("instructions", error))?;
    state
        .runtime
        .apply(InstallationEdit::WriteInstructions {
            content: body.content,
        })
        .await
        .map_err(refusal(&state, "failed to write the instructions"))?;
    let served = state.runtime.installation().instructions();
    Ok(Json(InstructionsResponse::new(
        served.found,
        served.written_to,
        true,
    )))
}

pub(crate) async fn projects(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Result<Json<ProjectsResponse>, ProblemDetail> {
    let projects = state
        .runtime
        .installation()
        .projects()
        .await
        .map_err(|error| ProblemDetail::internal_sanitized("failed to list projects", error))?
        .into_iter()
        .map(ProjectView::from)
        .collect();
    Ok(Json(ProjectsResponse { projects }))
}

pub(crate) async fn create_project(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<ProjectView>), ProblemDetail> {
    let body: ProjectNameRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("project", error))?;
    let name = body.name;
    state
        .runtime
        .apply(InstallationEdit::AddProject { name: name.clone() })
        .await
        .map_err(|error| project_refusal(error, state.config.relay_provider_errors))?;
    tracing::info!("added project '{name}' via HTTP");
    Ok((
        StatusCode::CREATED,
        Json(project_named(&state, &name).await?),
    ))
}

pub(crate) async fn rename_project(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<ProjectView>, ProblemDetail> {
    let body: ProjectNameRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("project patch", error))?;
    let to = body.name;
    state
        .runtime
        .apply(InstallationEdit::RenameProject {
            name: name.clone(),
            to: to.clone(),
        })
        .await
        .map_err(|error| project_refusal(error, state.config.relay_provider_errors))?;
    tracing::info!("renamed project '{name}' to '{to}' via HTTP");
    Ok(Json(project_named(&state, &to).await?))
}

pub(crate) async fn delete_project(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::MemoryWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    state
        .runtime
        .apply(InstallationEdit::RemoveProject { name: name.clone() })
        .await
        .map_err(|error| project_refusal(error, state.config.relay_provider_errors))?;
    tracing::info!("removed project '{name}' via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

/// The project `name` as the store has it after the edit that wrote it, with its counts.
async fn project_named(state: &ServeState, name: &str) -> Result<ProjectView, ProblemDetail> {
    let unread =
        |error: String| ProblemDetail::internal_sanitized("failed to read the project", error);
    state
        .runtime
        .installation()
        .projects()
        .await
        .map_err(|error| unread(error.to_string()))?
        .into_iter()
        .find(|project| project.name == name)
        .map(ProjectView::from)
        .ok_or_else(|| {
            unread(format!(
                "project '{name}' is not in the store after its write"
            ))
        })
}
