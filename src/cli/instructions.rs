//! `meka instructions`: where the standing instructions come from, and their text.

use std::path::PathBuf;

/// `meka instructions`: what the model is being told, and where that came from.
///
/// Four tiers feed one value and the conventional path appears in no config file, so the question
/// is otherwise only answerable by reading the source. The files `[instructions].files` names are
/// read against the directory this command runs in, which stands in for a session opened there.
pub(crate) fn run_instructions_subcommand(
    action: &crate::cli::InstructionsAction,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    match action {
        crate::cli::InstructionsAction::Show { format } => {
            // `--instructions` belongs to a run, not to this query, so it is deliberately not
            // consulted here; `None` resolves the persistent tiers only.
            let standing = meka_base::instructions::resolve_for_display(environment, directories)?;
            let listed = meka_base::instructions::read_files(
                &listed_entries(directories)?,
                &std::env::current_dir()?,
            );
            if *format == crate::cli::OutputFormat::Json {
                // Absent fields are left out, so a configuration with no instructions is `{}`.
                #[derive(serde::Serialize)]
                struct InstructionsView {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    source: Option<String>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    files: Option<String>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    content: Option<String>,
                }
                let source = standing.as_ref().map(|found| found.source.to_string());
                let files = listed.as_ref().map(|found| found.source.to_string());
                let content =
                    meka_base::instructions::join(standing.map(|found| found.text), listed);
                crate::cli::write_json(&InstructionsView {
                    source,
                    files,
                    content,
                })?;
                return Ok(());
            }
            if standing.is_none() && listed.is_none() {
                meka_base::streams::write_stderr_line(format!(
                    "No instructions configured; write them to {}.",
                    display_path(meka_base::instructions::instructions_file(directories)),
                ));
                return Ok(());
            }
            // Sources to stderr, text to stdout: the text is the data you asked for, so
            // `2>/dev/null` leaves something pipeable.
            if let Some(found) = &standing {
                meka_base::streams::write_stderr_line(format!("Source: {}", found.source));
            }
            if let Some(found) = &listed {
                meka_base::streams::write_stderr_line(format!("Files: {}", found.source));
            }
            meka_base::streams::write_stderr_line("");
            if let Some(text) =
                meka_base::instructions::join(standing.map(|found| found.text), listed)
            {
                meka_host::render::write_stdout_line(&text)?;
            }
        }
        crate::cli::InstructionsAction::Path { format } => {
            let current = std::env::current_dir()?;
            let listed = listed_entries(directories)?
                .into_iter()
                .map(|entry| meka_base::instructions::listed_path(&entry, &current));
            let entries: Vec<(String, bool)> = [
                meka_base::instructions::instructions_dir(directories),
                meka_base::instructions::instructions_file(directories),
            ]
            .into_iter()
            .flatten()
            .chain(listed)
            .map(|path| (path.display().to_string(), path.exists()))
            .collect();
            if *format == crate::cli::OutputFormat::Json {
                #[derive(serde::Serialize)]
                struct PathView<'a> {
                    path: &'a str,
                    exists: bool,
                }
                let views: Vec<PathView<'_>> = entries
                    .iter()
                    .map(|(path, exists)| PathView {
                        path,
                        exists: *exists,
                    })
                    .collect();
                crate::cli::write_json_listing("paths", &views)?;
                return Ok(());
            }
            if entries.is_empty() {
                meka_base::streams::write_stderr_line("No config directory.");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = entries
                .into_iter()
                .map(|(path, exists)| vec![path, if exists { "yes" } else { "no" }.to_string()])
                .collect();
            // The path is what you open, so it is shown in full.
            meka_host::render::write_stdout(meka_base::text::format_table(
                &[
                    meka_base::text::Column::content("Path"),
                    meka_base::text::Column::content("Exists"),
                ],
                &rows,
            ))?;
        }
    }
    Ok(())
}

/// `[instructions].files` as the config file has it, resolved the way a run resolves it.
fn listed_entries(directories: &meka_base::paths::Directories) -> anyhow::Result<Vec<PathBuf>> {
    let config = meka_base::config::load_config_file_or_err(directories)?;
    Ok(meka_base::config::resolve_instruction_files(
        config
            .instructions
            .unwrap_or_default()
            .files
            .as_deref()
            .unwrap_or_default(),
    ))
}

pub(crate) fn display_path(path: Option<std::path::PathBuf>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| "<no config directory>".to_string())
}
