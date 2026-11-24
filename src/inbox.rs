//! What an inbox item is: a message for a session from outside its turn, where it came from and
//! where it stands. The store's `inbox_items` table keeps them.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::conversation::InboxClass;

/// Where an item stands, derived from its stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboxState {
    Pending,
    Appended,
    Delivered,
    Withdrawn,
}

impl InboxState {
    /// The one spelling of this value: the HTTP view.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Appended => "appended",
            Self::Delivered => "delivered",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// Where an item came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InboxOrigin {
    /// A message somebody sent: who, as the header names them (what the client said, or `your
    /// parent agent`), or nobody. `None` when the client named nobody, and the header then names
    /// nobody: who sent a message is the client's fact, not one Meka guesses from the token that
    /// carried it.
    Sent { source: Option<String> },
    /// A schedule's fire.
    Fire(Fire),
}

/// What a fire is, beside its schedule's words (the item's `body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fire {
    pub(crate) schedule_id: String,
    /// What the schedule's gate printed, when it has a gate and the gate printed anything.
    pub(crate) gate_output: Option<String>,
    /// How many occurrences the fire stands for, at least 1.
    pub(crate) occurrences: u32,
    /// When the first of them was due.
    pub(crate) due_at: DateTime<Utc>,
    /// When the last of them fired.
    pub(crate) fired_at: DateTime<Utc>,
}

/// The schedules a turn opened on `items` is for: each fire's schedule, once and in order, when
/// every item is a fire, and `None` when any is a message somebody sent. The one rule for whose a
/// driver's turn is, read for the origin its requests report and for the source its row and its
/// feed name.
pub(crate) fn fired_schedules(items: &[InboxItem]) -> Option<Vec<String>> {
    let mut schedule_ids: Vec<String> = Vec::new();
    for item in items {
        let InboxOrigin::Fire(fire) = &item.origin else {
            return None;
        };
        if !schedule_ids.contains(&fire.schedule_id) {
            schedule_ids.push(fire.schedule_id.clone());
        }
    }
    Some(schedule_ids)
}

/// One row of the inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboxItem {
    pub(crate) id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) class: InboxClass,
    pub(crate) origin: InboxOrigin,
    pub(crate) body: String,
    pub(crate) created_at: DateTime<Utc>,
    /// Turns that opened on this item and failed before the provider accepted anything.
    pub(crate) attempts: u32,
    /// When its next attempt may run, while it waits after a failure or a held session.
    pub(crate) not_before: Option<DateTime<Utc>>,
    /// Why the last turn opened on it failed, as the host that runs the driver states an error
    /// (the API's error object, as JSON), while it waits to be tried again or once it was given
    /// up on for it. Opaque here: written and read by the host.
    pub(crate) last_error: Option<String>,
    pub(crate) appended_at: Option<DateTime<Utc>>,
    pub(crate) delivered_at: Option<DateTime<Utc>>,
    pub(crate) withdrawn_at: Option<DateTime<Utc>>,
    /// Why it was given up on, when it was.
    pub(crate) failure: Option<String>,
}

impl InboxItem {
    /// Where the item is in its life, read off its stamps: `pending` until its text is in the
    /// conversation, `appended` until a provider accepted a request carrying it, then `delivered`,
    /// which nothing unsays: a withdrawal that came once the text was in the conversation keeps the
    /// item from being offered again, not from having been read. Short of that, `withdrawn` once
    /// taken back, whatever it was before.
    pub(crate) fn state(&self) -> InboxState {
        if self.delivered_at.is_some() {
            InboxState::Delivered
        } else if self.withdrawn_at.is_some() {
            InboxState::Withdrawn
        } else if self.appended_at.is_some() {
            InboxState::Appended
        } else {
            InboxState::Pending
        }
    }
}
