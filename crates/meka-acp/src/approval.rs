//! The approval prompt as an editor shows it: the arguments it shows, the options it offers, and
//! the answer read back.

use agent_client_protocol::v1::schema::RequestPermissionOutcome;
use meka_base::ports::PermissionOutcome;

/// Every argument of a call awaiting approval, as a fenced block for the prompt's content.
///
/// The title names the destination; this is what would be written there. Pretty-printed JSON
/// rather than the screen's key-per-line rendering because an editor renders markdown, where a code
/// block keeps a multi-line `content` legible and a client-side width does the wrapping. JSON
/// escapes the C0 controls but neither the C1 ones nor a bidi override, which the model's text may
/// hold and which would reorder what the person reads, so those are taken out as the title's are;
/// `raw_input` carries the arguments as they are.
pub(super) fn approval_arguments_block(input: &serde_json::Value) -> String {
    let rendered = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
    format!(
        "```json\n{}\n```",
        meka_base::text::sanitize_stream_text(&rendered)
    )
}
/// Stable string IDs for the four permission options. The agent and the client must agree on these;
/// picking them as `const`s keeps the match arm in [`translate_permission_outcome`] honest.
pub(super) const OPTION_ALLOW_ONCE: &str = "allow_once";
pub(super) const OPTION_ALLOW_ALWAYS: &str = "allow_always";
pub(super) const OPTION_REJECT_ONCE: &str = "reject_once";
pub(super) const OPTION_REJECT_ALWAYS: &str = "reject_always";
/// Label for a sticky (`*Always`) permission option, naming the tool the decision actually covers.
///
/// A function rather than two `format!`s at the call site so the wording is assertable. The sticky
/// options are keyed on the tool name alone, and the prompt beside them shows one specific
/// invocation, so a bare "Always allow" reads as approving the command on screen when it approves
/// every call to that tool for the session. The tool name is the part that must not go missing.
pub(super) fn sticky_option_label(verb: &str, tool_name: &str) -> String {
    format!("Always {verb} any {tool_name}")
}

/// Indicates which sticky bucket the user just opted into, so the caller can update its set.
/// Internal to the permission flow.
pub(super) enum StickyDecision {
    AllowAlways,
    RejectAlways,
}
/// Map an ACP outcome to Meka's [`PermissionOutcome`] and fire `record_sticky` when the user picked
/// one of the `*_always` options. Pure function so it's easy to unit-test.
pub(super) fn translate_permission_outcome<F>(
    outcome: RequestPermissionOutcome,
    tool_name: &str,
    mut record_sticky: F,
) -> PermissionOutcome
where
    F: FnMut(StickyDecision),
{
    match outcome {
        RequestPermissionOutcome::Cancelled => PermissionOutcome::Canceled,
        RequestPermissionOutcome::Selected(selected) => {
            let option_id: &str = selected.option_id.0.as_ref();
            match option_id {
                OPTION_ALLOW_ONCE => PermissionOutcome::Allow,
                OPTION_ALLOW_ALWAYS => {
                    record_sticky(StickyDecision::AllowAlways);
                    PermissionOutcome::Allow
                }
                OPTION_REJECT_ONCE => PermissionOutcome::Deny,
                OPTION_REJECT_ALWAYS => {
                    record_sticky(StickyDecision::RejectAlways);
                    PermissionOutcome::Deny
                }
                other => {
                    tracing::debug!(
                        "request_permission for '{tool_name}' returned unknown option_id '{other}'; \
                         defaulting to Deny"
                    );
                    PermissionOutcome::Deny
                }
            }
        }
        // ACP's `RequestPermissionOutcome` is `#[non_exhaustive]`; any future variant we haven't
        // taught the agent about should fail closed.
        other => {
            tracing::debug!(
                "request_permission for '{tool_name}' returned unknown outcome {other:?}; \
                 defaulting to Deny"
            );
            PermissionOutcome::Deny
        }
    }
}

#[cfg(test)]
mod tests;
