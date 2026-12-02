//! `meka project`: the projects a session can be on, as rows of the store.
//!
//! A project is a memory tier beside the global one and nothing more, so the store is where it
//! lives: `add` writes the row, `rename` moves it with every session and memory on it in one
//! transaction, and `remove` refuses while any row still names it. Each is the runtime's edit of
//! the installation, and the listing its door's.

use meka_base::text::Precision;
use meka_runtime::{apply::InstallationEdit, process::Runtime};

use crate::cli::ProjectAction;

const PROJECT_COLUMNS: [meka_base::text::Column; 4] = [
    meka_base::text::Column::capped("Name", meka_base::text::NAME_WIDTH),
    meka_base::text::Column::content("Created"),
    meka_base::text::Column::content("Memories"),
    meka_base::text::Column::content("Sessions"),
];

pub(crate) async fn run(action: &ProjectAction, runtime: &Runtime) -> anyhow::Result<()> {
    match action {
        ProjectAction::Add { name } => {
            runtime
                .apply(InstallationEdit::AddProject { name: name.clone() })
                .await?;
            tracing::info!("added project '{name}'");
        }
        ProjectAction::List { format } => run_list(runtime, *format).await?,
        ProjectAction::Rename { name, new_name } => {
            runtime
                .apply(InstallationEdit::RenameProject {
                    name: name.clone(),
                    to: new_name.clone(),
                })
                .await?;
            // Read for the line alone, so only when the line is said.
            let followed = if tracing::enabled!(tracing::Level::INFO) {
                followed(runtime, new_name).await
            } else {
                String::new()
            };
            tracing::info!("renamed project '{name}' to '{new_name}'{followed}");
        }
        ProjectAction::Remove { name } => {
            runtime
                .apply(InstallationEdit::RemoveProject { name: name.clone() })
                .await?;
            tracing::info!("removed project '{name}'");
        }
    }
    Ok(())
}

/// What is on a project under `name`, its new name, as the tail of the line that says the rename:
/// the sessions and memories `meka project list` counts on it, which are what followed it, since
/// a rename takes a name no project has. A sub-agent's session follows its root and is not
/// counted, there or here. Nothing when it cannot be read.
async fn followed(runtime: &Runtime, name: &str) -> String {
    let projects = match runtime.installation().projects().await {
        Ok(projects) => projects,
        Err(error) => {
            tracing::debug!("failed to read what followed project '{name}': {error}");
            return String::new();
        }
    };
    projects
        .into_iter()
        .find(|project| project.name == name)
        .map(|project| {
            format!(
                "; it holds {} session(s) and {} memor(ies)",
                project.sessions, project.memories
            )
        })
        .unwrap_or_default()
}

async fn run_list(runtime: &Runtime, format: crate::cli::OutputFormat) -> anyhow::Result<()> {
    let views: Vec<meka_runtime::view::ProjectView> = runtime
        .installation()
        .projects()
        .await?
        .into_iter()
        .map(meka_runtime::view::ProjectView::from)
        .collect();
    match format {
        crate::cli::OutputFormat::Json => crate::cli::write_json_listing("projects", &views)?,
        crate::cli::OutputFormat::Plain if views.is_empty() => {
            meka_base::streams::write_stderr_line("No projects.");
        }
        crate::cli::OutputFormat::Plain => {
            let rows: Vec<Vec<String>> = views
                .iter()
                .map(|view| {
                    vec![
                        view.name.clone(),
                        super::session::format_stored_timestamp(
                            &view.created_at,
                            Precision::Minutes,
                        ),
                        view.memories.to_string(),
                        view.sessions.to_string(),
                    ]
                })
                .collect();
            meka_host::render::write_stdout(meka_base::text::format_table(
                &PROJECT_COLUMNS,
                &rows,
            ))?;
        }
    }
    Ok(())
}
