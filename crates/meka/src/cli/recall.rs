//! `meka recall`: the screen's recall.

use meka_runtime::process::Runtime;

pub(crate) fn run_recall_subcommand(
    runtime: &Runtime,
    action: &crate::cli::RecallAction,
) -> anyhow::Result<()> {
    let recall = runtime.recall()?;
    match action {
        crate::cli::RecallAction::List { limit, format } => {
            let entries = recall.recent(*limit as usize)?;
            if *format == crate::cli::OutputFormat::Json {
                crate::cli::write_json_listing("recall", &entries)?;
            } else if entries.is_empty() {
                meka_base::streams::write_stderr_line("No recall entries.");
            } else {
                for entry in entries {
                    meka_host::render::write_stdout_line(&entry)?;
                }
            }
        }
        crate::cli::RecallAction::Clear => {
            let removed = recall.clear()?;
            let noun = if removed == 1 { "entry" } else { "entries" };
            tracing::info!("cleared {removed} recall {noun}");
        }
    }
    Ok(())
}
