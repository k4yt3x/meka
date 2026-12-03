//! `meka tool`: the built-in tool catalog as the model would see it, and any one built-in's schema.

use meka_base::error::MekaError;
use meka_runtime::{process::Runtime, view::ToolDefinitionView};

/// The columns of both tool tables, `meka tool list` and `meka mcp tools`: they answer the same
/// questions about a tool and are read side by side. The name is what the reader retypes into
/// `[tools]`, a per-tool `permission` or `--eager-load-tool`, and no command prints it in full
/// elsewhere, so it is never cut.
pub(super) const TOOL_TABLE_COLUMNS: [meka_base::text::Column; 5] = [
    meka_base::text::Column::content("Name"),
    meka_base::text::Column::content("Permission"),
    meka_base::text::Column::content("Source"),
    meka_base::text::Column::content("Status"),
    meka_base::text::Column::remainder("Description"),
];

/// Handle `meka tool <action>`, over the built-in tools of `runtime`.
pub(crate) fn run_tool_subcommand(
    runtime: &Runtime,
    action: &crate::cli::ToolAction,
) -> anyhow::Result<()> {
    // The permission and status columns come from config, so rendering them off defaults would
    // misreport every tool the user has overridden.
    runtime.installation().require_readable_config()?;
    match action {
        crate::cli::ToolAction::List { format } => {
            let views = runtime.builtin_tools()?.list();
            if *format == crate::cli::OutputFormat::Json {
                crate::cli::write_json_listing("tools", &views)?;
                return Ok(());
            }
            let rows: Vec<Vec<String>> = views
                .iter()
                .map(|view| {
                    vec![
                        view.tool.name.clone(),
                        view.tool.required_permission.to_string(),
                        view.permission_source.to_string(),
                        status_word(view.enabled, view.tool.deferred).to_string(),
                        meka_base::text::prose_cell(&view.tool.description),
                    ]
                })
                .collect();
            meka_host::render::write_stdout(meka_base::text::format_table(
                &TOOL_TABLE_COLUMNS,
                &rows,
            ))?;
        }
        crate::cli::ToolAction::Show { name, format } => {
            let tools = runtime.builtin_tools()?;
            let Some(shown) = tools.show(name) else {
                let hint = tools.nearest(name);
                let remedy = if hint.is_empty() {
                    "; list them with `meka tool list`".to_string()
                } else {
                    format!(".{hint}")
                };
                // Without `unknown_name`'s list: every built-in would be a listing, which the
                // remedy names.
                return Err(MekaError::Usage(format!(
                    "{}{remedy}",
                    meka_base::text::no_entry_named("tool", name)
                ))
                .into());
            };
            if *format == crate::cli::OutputFormat::Json {
                crate::cli::write_json(&shown)?;
                return Ok(());
            }
            meka_host::render::write_stdout(render_shown(&shown)?)?;
        }
    }
    Ok(())
}

/// The one word the tables give a tool's standing with the config.
fn status_word(enabled: bool, deferred: bool) -> &'static str {
    match (enabled, deferred) {
        (false, _) => "disabled",
        (true, true) => "deferred",
        (true, false) => "enabled",
    }
}

/// The plain rendering of `meka tool show`: the fields, then the description and the schema
/// indented under a bare heading, as `schedule show` lays out a prompt, so a line of the
/// description cannot read as another field.
fn render_shown(shown: &ToolDefinitionView) -> serde_json::Result<String> {
    let tool = &shown.tool;
    let fields = [
        ("name", tool.tool.name.clone()),
        ("permission", tool.tool.required_permission.to_string()),
        ("source", tool.permission_source.to_string()),
        (
            "status",
            status_word(tool.enabled, tool.tool.deferred).to_string(),
        ),
        ("description", String::new()),
    ];
    let mut out = meka_base::text::format_fields(&fields);
    for line in tool.tool.description.lines() {
        // A blank line stays blank rather than ending in the indent.
        if !line.trim().is_empty() {
            out.push_str("  ");
            out.push_str(&meka_base::text::sanitize_to_line(line, usize::MAX));
        }
        out.push('\n');
    }
    out.push_str("parameters:\n");
    for line in serde_json::to_string_pretty(&shown.parameters)?.lines() {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    Ok(out)
}
