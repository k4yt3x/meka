//! The Google backends.
//!
//! Two live here, on two wires Google serves Gemini over. The wires differ in every shape and share
//! what Google's models ask of both, which is written here once: where a thought signature goes
//! back, the placeholder that stands in for one, and the calls a result's function is named from.
//!
//! - [`interactions`]: `gemini-interactions`, Google's Interactions API, `POST
//!   {base}/interactions`, against `generativelanguage.googleapis.com/v1beta` or whatever endpoint
//!   `base_url` names, authenticated by an API key. Its wire format lives in [`interactions_wire`],
//!   apart from the backend as [`crate::openai::responses_wire`] is from its two, so the encoder
//!   and the stream decoder stay pure.
//! - [`subscription`]: `google-ai-subscription`, `generateContent` in the envelope Cloud Code wraps
//!   it in, authenticated by a Google AI subscription's OAuth tokens and shaped as the Antigravity
//!   CLI shapes its requests. Its wire format lives in [`generate_content_wire`].

pub(crate) mod generate_content_wire;
pub(crate) mod interactions;
pub(crate) mod interactions_wire;
pub(crate) mod subscription;

pub(crate) use interactions::GeminiInteractionsProvider;
use meka_base::conversation::{ContentBlock, Message, OpaqueReasoning};
pub(crate) use subscription::GoogleAiSubscriptionProvider;

/// The signature Google documents for a function call the API did not generate: the FAQ of its
/// thought signatures guide, <https://aistudio.google.com/docs/thought-signatures>, which the
/// Interactions endpoint's own rejection points to. Both wires reject a call in the current turn
/// that carries no signature, and take this in a signature's place.
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// The signature of a thinking block's `opaque` reasoning when it goes back to the endpoint at
/// `origin`: a signature is a blob only its issuer can open, so one another origin issued, or one
/// that records no origin, is not sent.
fn replayed_signature<'a>(
    opaque: Option<&'a OpaqueReasoning>,
    origin: Option<&str>,
) -> Option<&'a str> {
    match opaque {
        Some(OpaqueReasoning::ThoughtSignature {
            signature,
            origin: Some(issuer),
        }) if origin == Some(issuer.as_str()) => Some(signature),
        _ => None,
    }
}

/// The calls `message` makes, each id with its name: a result names the function it answers, which
/// only its call states.
fn calls_of(message: &Message) -> impl Iterator<Item = (&str, &str)> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
        _ => None,
    })
}
