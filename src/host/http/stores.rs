//! The stores: skills, memories, the standing instructions and the projects, each
//! one call on the runtime's door for it.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use meka_base::{error::MekaError, skills::SkillWrite};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        installation::refusal,
        scope,
        state::ServeState,
    },
    runtime::apply::InstallationEdit,
    view::{MemoryDetail, ProjectView, SkillDetail},
};

/// `GET /v1/skills/{name}`: one skill, body included.
#[utoipa::path(
    get,
    path = "/v1/skills/{name}",
    tag = "skills",
    params(("name" = String, Path, description = "Skill name")),
    responses(
        (status = 200, description = "Skill with its body", body = SkillDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such skill", body = ProblemDetail),
        (status = 422, description = "The skill exists but its SKILL.md does not parse", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["skills:r"]))
)]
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

/// `PUT /v1/skills/{name}`: create or update a skill.
#[utoipa::path(
    put,
    path = "/v1/skills/{name}",
    tag = "skills",
    params(("name" = String, Path, description = "Skill name, lowercase letters, digits, hyphens")),
    request_body = WriteSkillRequest,
    responses(
        (status = 200, description = "Skill written", body = SkillDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "The skill store is disabled", body = ProblemDetail),
        (status = 409, description = "The skill lives in a read-only root from `[skills] additional_directories`", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid name, empty description, or an unwritable path", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["skills:w"]))
)]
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

/// `DELETE /v1/skills/{name}`: remove a skill and everything bundled with it.
#[utoipa::path(
    delete,
    path = "/v1/skills/{name}",
    tag = "skills",
    params(("name" = String, Path, description = "Skill name")),
    responses(
        (status = 204, description = "Skill removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such skill", body = ProblemDetail),
        (status = 409, description = "The skill lives in a read-only root from `[skills] additional_directories`", body = ProblemDetail),
        (status = 422, description = "Invalid name, or a symlinked skill directory", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["skills:w"]))
)]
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

#[utoipa::path(
    get,
    path = "/v1/memories",
    tag = "memory",
    params(MemoryListQuery),
    responses(
        (status = 200, description = "Memory index, or the memories a search found", body = MemoryListResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:r"]))
)]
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

/// `GET /v1/memories/{name}`: one memory, body included.
#[utoipa::path(
    get,
    path = "/v1/memories/{name}",
    tag = "memory",
    params(("name" = String, Path, description = "Memory name"), MemoryLookupQuery),
    responses(
        (status = 200, description = "Memory with its body", body = MemoryDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such memory", body = ProblemDetail),
        (status = 422, description = "The name is in several projects and `project` named none", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:r"]))
)]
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

/// `PUT /v1/memories/{name}`: create or update a memory.
#[utoipa::path(
    put,
    path = "/v1/memories/{name}",
    tag = "memory",
    params(("name" = String, Path, description = "Memory name, [A-Za-z0-9_-]")),
    request_body = WriteMemoryRequest,
    responses(
        (status = 200, description = "Memory written", body = MemoryDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid name, empty description, an unknown project, a name another tier holds, or an inline body the budget cannot take", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:w"]))
)]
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

/// `DELETE /v1/memories/{name}`: remove a memory.
#[utoipa::path(
    delete,
    path = "/v1/memories/{name}",
    tag = "memory",
    params(("name" = String, Path, description = "Memory name"), MemoryLookupQuery),
    responses(
        (status = 204, description = "Memory removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such memory", body = ProblemDetail),
        (status = 422, description = "Invalid name, or a name in several projects with none named", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:w"]))
)]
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

/// `GET /v1/instructions`: the standing instructions this server's agents run under.
#[utoipa::path(
    get,
    path = "/v1/instructions",
    tag = "discovery",
    responses(
        (status = 200, description = "Resolved standing instructions", body = InstructionsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `PUT /v1/instructions`: write the standing instructions to `instructions.md` in the config
/// directory, and run the sessions that open from now on under them.
///
/// Refused when that file is not what this server reads: `--instructions`, `MEKA_INSTRUCTIONS`,
/// `MEKA_INSTRUCTIONS_FILE` or the `instructions/` directory stands above it, so a write would
/// change nothing a session sees, which is the one thing a write must not quietly do. Under
/// `config:w`, with the rest of the installation: the text is the persona every session runs
/// under.
#[utoipa::path(
    put,
    path = "/v1/instructions",
    tag = "installation",
    request_body = WriteInstructionsRequest,
    responses(
        (status = 200, description = "Written; the instructions as this server now holds them", body = InstructionsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 409, description = "Another source is in charge of the instructions, so the file would change nothing; `detail` names it", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `GET /v1/projects`: every project, with how many memories and sessions each holds.
#[utoipa::path(
    get,
    path = "/v1/projects",
    tag = "projects",
    responses(
        (status = 200, description = "Every project, with its counts", body = ProjectsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(
        ("bearerAuth" = ["sessions:r"]),
        ("bearerAuth" = ["mcp:r"]),
        ("bearerAuth" = ["skills:r"]),
        ("bearerAuth" = ["memory:r"]),
        ("bearerAuth" = ["schedule:r"]),
        ("bearerAuth" = ["config:r"])
    )
)]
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

/// `POST /v1/projects`: add a project.
///
/// Under `memory:w`, with the rename and the removal: a project is a memory tier and nothing
/// else, so the scope that writes the tiers is the one that opens and closes them.
#[utoipa::path(
    post,
    path = "/v1/projects",
    tag = "projects",
    request_body = ProjectNameRequest,
    responses(
        (status = 201, description = "Project added", body = crate::view::ProjectView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid name, or one a project already has, exactly or under case folding", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:w"]))
)]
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

/// `PATCH /v1/projects/{name}`: rename a project, moving every session and memory on it.
#[utoipa::path(
    patch,
    path = "/v1/projects/{name}",
    tag = "projects",
    params(("name" = String, Path, description = "Project name")),
    request_body = ProjectNameRequest,
    responses(
        (status = 200, description = "The project under its new name", body = crate::view::ProjectView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such project", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid new name, or one another project has, exactly or under case folding", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:w"]))
)]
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

/// `DELETE /v1/projects/{name}`: remove a project nothing is on.
#[utoipa::path(
    delete,
    path = "/v1/projects/{name}",
    tag = "projects",
    params(("name" = String, Path, description = "Project name")),
    responses(
        (status = 204, description = "Project removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such project", body = ProblemDetail),
        (status = 422, description = "A memory or a session is still on the project; `detail` carries the counts", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["memory:w"]))
)]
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

/// Turn a store-layer `Err(String)` into a 422. Every one of them is a statement about the caller's
/// input (bad name, empty description, a symlink in the way), not a server fault.
pub(crate) fn store_error(message: String) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        message,
    )
}

pub(crate) fn not_found(noun: &str, name: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        meka_base::text::no_entry_named(noun, name),
    )
}

/// The store is switched off, or Meka failed to resolve its config directory.
///
/// `not-found` rather than `invalid-body`: nothing is wrong with the request, there is simply
/// nowhere to write. A client switching on `type` would read `invalid-body` as "fix your JSON" and
/// retry forever against a store that does not exist.
pub(crate) fn store_disabled(noun: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("{noun} is disabled, or Meka failed to resolve its config directory"),
    )
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteSkillRequest {
    /// One line saying when to reach for this skill. Required; an empty description produces a
    /// skill that cannot be loaded again.
    pub(crate) description: String,
    /// 0..=9, lower listed first. Omit to keep an existing skill's priority; defaults to 5 on
    /// creation.
    #[serde(default)]
    pub(crate) priority: Option<u8>,
    /// The `SKILL.md` body. Omit to keep the existing body when updating; send `""` to clear it.
    /// The same semantics as `memory_write` and `skill_write`, which exist so a caller correcting
    /// a description does not have to resend a body it never wanted to touch.
    #[serde(default)]
    pub(crate) body: Option<String>,
    /// Attribution. Recorded on creation only; an existing skill keeps whatever author it already
    /// had, so editing a hand-written skill never reassigns it.
    #[serde(default)]
    pub(crate) author: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct MemoryListResponse {
    pub(crate) memories: Vec<MemoryDetail>,
}

/// Turn a store error into a 500 that says which call failed without leaking the query.
pub(crate) fn memory_failure(error: meka_base::error::MekaError) -> ProblemDetail {
    ProblemDetail::internal_sanitized("memory store unavailable", error)
}

/// `GET /v1/memories`: the memory index, most important first.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct MemoryListQuery {
    /// Words to search for. The memories the agent's own `memory_search` would find for them,
    /// best first, each with the `excerpt` it was found on; absent, the whole index.
    #[serde(default)]
    pub(crate) q: Option<String>,
    /// How many a search answers with at most. Default 10, clamped to 1..25. Ignored without
    /// `q`.
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    /// Only memories whose references name this: a memory name, path, URL or id, matched whole
    /// and without regard to case.
    #[serde(default)]
    pub(crate) referencing: Option<String>,
    /// Only memories not verified within this long, e.g. `90d`.
    #[serde(default)]
    pub(crate) unverified: Option<String>,
    /// Only memories whose expiry has passed.
    #[serde(default)]
    pub(crate) expired: Option<bool>,
    /// Only one tier: a project's memories, or the global tier for an empty value. Absent, every
    /// tier.
    #[serde(default)]
    pub(crate) project: Option<String>,
}

impl MemoryListQuery {
    /// The memories the query selects: the same filter the agent's tool and the CLI take, so the
    /// three doors select the same rows.
    pub(crate) fn filter(&self) -> Result<crate::runtime::doors::MemoryFilter, ProblemDetail> {
        Ok(crate::runtime::doors::MemoryFilter {
            view: crate::runtime::doors::MemoryView::for_operator(self.project.as_deref()),
            referencing: self
                .referencing
                .clone()
                .filter(|target| !target.trim().is_empty()),
            unverified_for: match self
                .unverified
                .as_deref()
                .filter(|window| !window.trim().is_empty())
            {
                Some(window) => Some(
                    meka_base::memory::parse_unverified_window(window)
                        .map_err(|message| store_error(format!("unverified: {message}")))?,
                ),
                None => None,
            },
            expired: self.expired.unwrap_or(false),
        })
    }

    /// The words to search for, none for the whole index.
    pub(crate) fn words(&self) -> Option<String> {
        self.q.clone().filter(|words| !words.trim().is_empty())
    }

    /// How many a search answers with at most.
    pub(crate) fn limit(&self) -> usize {
        self.limit.unwrap_or(10).clamp(1, 25) as usize
    }
}

/// `?project=` on the single-memory routes: the tier the name is in, for a name that is in
/// several projects; the global tier for an empty value.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct MemoryLookupQuery {
    #[serde(default)]
    pub(crate) project: Option<String>,
}

impl MemoryLookupQuery {
    /// The tiers the name is looked for in, as an operator sees them.
    pub(crate) fn view(&self) -> crate::runtime::doors::MemoryView {
        crate::runtime::doors::MemoryView::for_operator(self.project.as_deref())
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteMemoryRequest {
    /// One line saying what this memory is for.
    pub(crate) description: String,
    /// 0..=9, lower first. Omit to keep an existing memory's priority; defaults to 5 on creation.
    #[serde(default)]
    pub(crate) priority: Option<u8>,
    /// Lowercase labels (`[a-z0-9-]`, at most 10). Omit to keep an existing memory's tags; send
    /// `[]` to clear them.
    #[serde(default)]
    pub(crate) tags: Option<Vec<String>>,
    /// Omit to keep the existing body when updating; send `""` to clear it.
    #[serde(default)]
    pub(crate) body: Option<String>,
    /// How the memory reaches the agent's context: `inline`, `index` or `search`. Omit to keep;
    /// defaults to `index` on creation.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) load: Option<meka_base::memory::Load>,
    /// What the memory depends on: memory names, paths, URLs or ids, one line each, at most 20.
    /// Omit to keep; send `[]` to clear.
    #[serde(default)]
    pub(crate) references: Option<Vec<String>>,
    /// Where the fact came from, one line. Omit to keep; send `""` to clear.
    #[serde(default)]
    pub(crate) source: Option<String>,
    /// `true` when this write verifies the fact is current, which moves `verified_at`.
    #[serde(default)]
    pub(crate) verified: Option<bool>,
    /// When the memory stops applying: RFC 3339, or `YYYY-MM-DD` for the whole of that day.
    /// Omit to keep; send `""` to clear.
    #[serde(default)]
    pub(crate) expires: Option<String>,
    /// The project to file the memory in, which must be one the store has; `""` is the global
    /// tier. Omit to keep an existing memory's tier, or to file a new one as global. Naming
    /// the other tier for an existing memory moves it; a name a global memory and a project memory
    /// would share is refused.
    #[serde(default)]
    pub(crate) project: Option<String>,
}

impl WriteMemoryRequest {
    /// The write of memory `name` the body asks for, as the memory door takes it: every door's
    /// rules are the door's to ask, an existing memory updated or moved.
    pub(crate) fn into_write(self, name: String) -> crate::runtime::doors::MemoryWrite {
        crate::runtime::doors::MemoryWrite {
            name,
            view: crate::runtime::doors::MemoryView::All,
            project: self.project,
            description: Some(self.description),
            tags: self.tags,
            body: self.body,
            priority: self.priority,
            load: self.load,
            references: self.references,
            source: self.source,
            expires: self.expires,
            verified: self.verified.unwrap_or(false),
            if_exists: crate::runtime::doors::IfExists::Replace,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct InstructionsResponse {
    /// Where the instructions came from, for an operator diagnosing "why is it behaving like
    /// that". Absent when none are configured, and for a caller without `config:r` or `config:w`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    /// The resolved instruction text the agent runs under, omitted when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<String>,
    /// The file `PUT /v1/instructions` writes, `instructions.md` in the config directory, when
    /// that file is what this server reads; absent when another source is in charge, and for a
    /// caller without `config:r` or `config:w`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    /// Whether `PUT /v1/instructions` would change what this server's sessions run under.
    pub(crate) writable: bool,
}

impl InstructionsResponse {
    /// The instructions `found`, which a write would land in `path` for, with both of where they
    /// are shown only when `shows_paths`.
    pub(crate) fn new(
        found: Option<meka_base::instructions::Instructions>,
        path: Option<std::path::PathBuf>,
        shows_paths: bool,
    ) -> Self {
        Self {
            source: found
                .as_ref()
                .filter(|_| shows_paths)
                .map(|found| found.source.to_string()),
            content: found.map(|found| found.text),
            writable: path.is_some(),
            path: path
                .filter(|_| shows_paths)
                .map(|path| path.display().to_string()),
        }
    }
}

/// The body of `PUT /v1/instructions`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteInstructionsRequest {
    /// The standing instructions, written whole to `instructions.md`; blank removes the file.
    pub(crate) content: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ProjectsResponse {
    pub(crate) projects: Vec<crate::view::ProjectView>,
}

/// The body of `POST /v1/projects` and of `PATCH /v1/projects/{name}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectNameRequest {
    /// The project's name, `[A-Za-z0-9][A-Za-z0-9_-]*`, compared exactly and refused when it
    /// differs from an existing name only by case. On a `PATCH`, the name the project moves to.
    pub(crate) name: String,
}

/// What a project door's refusal is on the wire. The path's name, when no project has it, is the
/// resource that is not there, said in the words every door refuses an unknown project with;
/// every other refusal is the store's own sentence about what was sent, and a database fault is
/// the sanitized 500.
pub(crate) fn project_refusal(error: meka_base::error::MekaError, relay: bool) -> ProblemDetail {
    match error {
        unknown @ meka_base::error::MekaError::UnknownProject { .. } => ProblemDetail::new(
            ErrorKind::NotFound,
            StatusCode::NOT_FOUND,
            unknown.sentence(),
        ),
        error => ProblemDetail::for_error(&error, relay),
    }
}
