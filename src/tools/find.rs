//! `file_find` tool: glob-pattern file discovery.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
};

use super::{
    Tool, ToolOutput,
    util::{WalkBudget, WalkStop, optional_str, redirects_to_scratchpad, require_str},
};
use crate::provider::ToolDefinition;

/// Default inline result cap when the agent isn't redirecting to the scratchpad and didn't pass an
/// explicit `limit`. Single source of truth for the description and the runtime default.
const DEFAULT_INLINE_RESULTS: usize = 500;

/// What one walk produced, including the parts the caller has to disclose: a walk that was cut
/// short reports fewer matches than exist, which is only safe if the output says so.
struct FindOutcome {
    matches: Vec<String>,
    total: usize,
    unreadable: usize,
    timed_out: bool,
    budget_secs: u64,
}

/// What a walk has found so far. The walk's thread writes it as it goes, and `execute` reads it
/// when the budget's deadline comes first, so the call answers on time with what was found while
/// the thread is still inside one of `glob`'s directory reads.
#[derive(Default)]
struct Found {
    matches: Vec<String>,
    /// Continues past the storage cap so the truncation message can report the real number of
    /// matches. The cap bounds only what is stored: a pattern that matches nothing never reaches
    /// it, so the cap is not a bound on the walk. The budget is.
    total: usize,
    /// A pattern rooted high in the tree crosses directories the user cannot read, one
    /// `GlobError` each; a `/`-rooted walk logging every one at `warn` would produce gigabytes of
    /// log output, so they are counted here and reported once.
    unreadable: usize,
}

impl Found {
    /// The outcome of a walk that ended with what `self` holds. Copied rather than taken: the
    /// walk's own end and the deadline can come together, and whichever answers must see all of
    /// it.
    fn outcome(&self, timed_out: bool, budget: &WalkBudget) -> FindOutcome {
        FindOutcome {
            matches: self.matches.clone(),
            total: self.total,
            unreadable: self.unreadable,
            timed_out,
            budget_secs: budget.budget_secs(),
        }
    }
}

pub(super) struct FindFilesTool {
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for FindFilesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "file_find".to_string(),
            description: format!(
                "Find paths matching a glob. Search the relevant workspace or subtree; avoid filesystem-wide scans unless needed. Inline results default to {DEFAULT_INLINE_RESULTS}; set `limit` to change the cap or `scratchpad` to collect all results within the search time budget."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "glob": {
                        "type": "string",
                        "description": "Glob pattern to match files against."
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory to search in. Omit to search the workspace: the working directory and the additional workspace directories the environment context lists. Set it to search a specific subtree."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "default": DEFAULT_INLINE_RESULTS,
                        "description": format!(
                            "Maximum results to return. Defaults to {} when output is inline, \
                             unbounded when `scratchpad` is set. Pass an explicit value to \
                             override either default.",
                            DEFAULT_INLINE_RESULTS,
                        )
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["glob"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let cancellation = context.cancellation.clone();
        let pattern = require_str(&input, "glob", "file_find")?;
        // An explicit `path` searches exactly that tree, resolved against the per-session cwd so
        // the search runs in the right place regardless of where the process was launched. With no
        // `path`, sweep every workspace root: in a multi-root ACP workspace, searching only `cwd`
        // silently misses whole folders the user can see in their editor.
        let base_paths = match optional_str(&input, "path", "file_find")? {
            Some(raw) => vec![meka_base::workspace::resolve_against_cwd(
                &self.site.cwd,
                raw,
            )],
            None => meka_base::workspace::glob_roots(&self.site.cwd, &self.site.roots),
        };
        let fence = self.site.read_scope().fence(&self.site.cwd);
        let mut full_patterns: Vec<String> = Vec::with_capacity(base_paths.len());
        for base in &base_paths {
            // A root the caller named inside Meka's own directories, or outside the readable
            // roots, is refused, as `file_search` refuses it; a walk that reaches either from
            // above skips what it finds there in `run_walk`.
            if let Some(message) = fence.refusal(base) {
                return Err(MekaError::ToolExecution {
                    tool_name: "file_find".to_string(),
                    message,
                });
            }
            // Normalized through the type rather than by trimming a character:
            // `trim_end_matches('/')` leaves a Windows `C:\work\` alone and yields `C:\work\/*.md`,
            // whose meaning then depends on `glob`'s separator handling rather than on anything
            // Meka decided. Re-collecting the components drops a trailing separator on both
            // platforms. A trailing separator is reachable: `resolve_against_cwd` preserves one,
            // and an ACP client may send it in `additionalDirectories`.
            let base: std::path::PathBuf = base.components().collect();
            // `glob` takes a `&str` and there is no byte-oriented entry point, so a root that is
            // not valid UTF-8 cannot be searched. Refused loudly: `to_string_lossy` would name a
            // path that does not exist and report "No files found" as a definitive answer.
            let Some(base) = base.to_str() else {
                return Err(MekaError::ToolExecution {
                    tool_name: "file_find".to_string(),
                    message: format!(
                        "workspace directory '{}' is not valid UTF-8, and the glob matcher cannot accept it. Pass an explicit `path` inside a directory that is, or rename the directory.",
                        base.display()
                    ),
                });
            };
            // The base is escaped, the caller's `glob` is not: a root is a literal directory,
            // and a client is free to have one named `2024*` or `notes[1]`. Without this those
            // parse as wildcards, silently widening the search past the named roots.
            full_patterns.push(format!("{}/{}", glob::Pattern::escape(base), pattern));
        }

        // Cap precedence:
        //   1. explicit `limit` parameter: honored, from its schema's minimum of 1
        //   2. no limit + `scratchpad` set: unbounded (preserves the "collect everything" escape
        //      hatch)
        //   3. otherwise: DEFAULT_INLINE_RESULTS
        let explicit_limit =
            super::util::optional_count(&input, "limit", "file_find")?.map(|limit| limit.max(1));
        let cap = match explicit_limit {
            Some(limit) => limit,
            None if redirects_to_scratchpad(&input) => usize::MAX,
            None => DEFAULT_INLINE_RESULTS,
        };

        // One budget for the whole call, not one per root: `WalkBudget::new` stamps its deadline at
        // construction, so a per-root budget would silently give a four-root workspace four times
        // the ceiling. `run_walk` walks the roots in order under this single deadline.
        let budget = Arc::new(WalkBudget::new(cancellation.clone()));
        let found = Arc::new(Mutex::new(Found::default()));
        let walk = tokio::task::spawn_blocking({
            let budget = budget.clone();
            let found = found.clone();
            move || run_walk(&full_patterns, cap, &budget, &fence, &found)
        });
        let walk = async {
            walk.await.map_err(|error| MekaError::ToolExecution {
                tool_name: "file_find".to_string(),
                message: format!("task join error: {error}"),
            })?
        };

        // Race the walk against the token and the budget's deadline rather than just awaiting it.
        // The walk checks both itself, but `glob`'s iterator does its directory reads inside
        // `next()`, so a walk that finds neither a match nor an error for a long stretch sits
        // between checks and would otherwise hold the turn open past either. Returning here
        // detaches that thread, which runs on until the iterator next yields, where it checks the
        // budget, or to the end of its tree.
        let outcome = answer_by_the_deadline(walk, &found, &budget, &cancellation).await?;

        Ok(ToolOutput::text(render_outcome(&outcome, cap), false))
    }
}

/// What the walk ends with, unless the call is canceled first or the budget's deadline comes
/// first; at the deadline it is what the walk has put in `found` by then, marked incomplete.
async fn answer_by_the_deadline(
    walk: impl Future<Output = Result<FindOutcome>>,
    found: &Mutex<Found>,
    budget: &WalkBudget,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<FindOutcome> {
    tokio::select! {
        outcome = walk => outcome,
        _ = cancellation.cancelled() => Err(MekaError::Interrupted),
        _ = tokio::time::sleep_until(budget.deadline()) => {
            Ok(meka_base::sync::lock(found).outcome(true, budget))
        }
    }
}

/// The blocking half of `file_find`. Consults `budget` once per entry the glob iterator yields,
/// which is what makes an over-broad walk stoppable at all: nothing outside this loop can end it,
/// because a `spawn_blocking` task that has started cannot be aborted.
///
/// `full_patterns` holds one rooted glob per workspace root, walked in order under a single shared
/// `budget`. Counts accumulate across roots so the caller's cap and truncation message describe the
/// whole search rather than its last leg, and a timeout part-way through root two still reports the
/// matches root one produced. All of it is kept in `found`, which the call reads when the
/// budget's deadline comes before the walk's end.
fn run_walk(
    full_patterns: &[String],
    cap: usize,
    budget: &WalkBudget,
    fence: &meka_base::workspace::ReadFence,
    found: &Mutex<Found>,
) -> Result<FindOutcome> {
    // Roots are kept even when one nests inside another (see `glob_roots`), so a pattern that
    // crosses directories can match the same file from two of them: with roots `/work` and
    // `/work/main`, `**/*.md` finds `/work/main/README.md` under both. Deduplicate here rather
    // than by pruning roots, which is what would lose files. Skipped for a single pattern, which
    // cannot repeat a path, so the common case allocates nothing.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut timed_out = false;

    'roots: for full_pattern in full_patterns {
        // Checked here as well as per entry, for the same reason `walk_directory` checks at the top
        // of its outer loop: a root whose glob yields nothing never enters the inner loop, so a run
        // of empty or missing roots would advance through the whole list without consulting the
        // budget once, ignoring both the deadline and a `session/cancel`.
        match budget.check() {
            Some(WalkStop::Canceled) => return Err(MekaError::Interrupted),
            Some(WalkStop::TimedOut) => {
                timed_out = true;
                break 'roots;
            }
            None => {}
        }

        // Escaping the base means the root can no longer make the combined pattern invalid, so a
        // compile failure here is the caller's `pattern` and every root would fail the same way.
        // That is a caller mistake worth reporting loudly: degrading it to "no files found" would
        // hand the model a definitive-looking answer to a question that was never asked.
        let paths = glob::glob(full_pattern).map_err(|error| MekaError::ToolExecution {
            tool_name: "file_find".to_string(),
            message: format!("invalid glob pattern '{full_pattern}': {error}"),
        })?;

        for entry in paths {
            match budget.check() {
                Some(WalkStop::Canceled) => return Err(MekaError::Interrupted),
                Some(WalkStop::TimedOut) => {
                    timed_out = true;
                    break 'roots;
                }
                None => {}
            }
            match entry {
                // `glob` follows symlinked directories, so a match is judged on its real path: a
                // link out of the workspace into the store must not list what the store holds.
                Ok(path) if fence.hides(&path) => {}
                Ok(path) => {
                    let rendered = path.display().to_string();
                    if full_patterns.len() > 1 && !seen.insert(rendered.clone()) {
                        continue;
                    }
                    let mut found = meka_base::sync::lock(found);
                    found.total += 1;
                    if found.matches.len() < cap {
                        found.matches.push(rendered);
                    }
                }
                Err(error) => {
                    meka_base::sync::lock(found).unreadable += 1;
                    tracing::debug!("glob error: {error}");
                }
            }
        }
    }

    Ok(meka_base::sync::lock(found).outcome(timed_out, budget))
}

/// Render the walk for the model. A truncated, timed-out, or error-riddled walk has to say so even
/// when it found nothing: a bare "No files found" on a search that never finished reads as a
/// definitive answer, and the model acts on it as one.
fn render_outcome(outcome: &FindOutcome, cap: usize) -> String {
    let mut notes: Vec<String> = Vec::new();
    if outcome.total > outcome.matches.len() {
        notes.push(format!(
            "showed first {} of {} matches; refine `glob` to narrow, pass `limit: <n>` to \
             raise the cap, or pass `scratchpad: \"name\"` to collect them all",
            cap, outcome.total,
        ));
    }
    if outcome.timed_out {
        notes.push(format!(
            "search was still running after {}s and was stopped, so this list is incomplete: \
             narrow `path` to a smaller subtree or make `glob` more specific",
            outcome.budget_secs,
        ));
    }
    if outcome.unreadable > 0 {
        notes.push(format!(
            "{} path(s) could not be read and were skipped",
            outcome.unreadable,
        ));
    }

    let body = if outcome.matches.is_empty() {
        "No files found matching the pattern.".to_string()
    } else {
        outcome.matches.join("\n")
    };
    if notes.is_empty() {
        body
    } else {
        format!("{}\n\n... ({})", body, notes.join("; "))
    }
}

#[cfg(test)]
mod tests;
