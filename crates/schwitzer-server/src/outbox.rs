//! Commit-then-publish: the one way the server changes state and tells its subscribers.
//!
//! A change pushes its events into an [`Outbox`] while it runs in a store transaction; [`commit`]
//! commits and only then publishes them, still under the store's lock, so events reach
//! subscribers in commit order.

use rusqlite::Connection;
use schwitzer_proto::{ApiError, Event, MemberId, RoomId};

use crate::store::{self, R};
use crate::{Shared, State};

/// Who receives an event: every member of the room as the transaction leaves it, or given members.
pub(crate) enum Audience {
    /// Every member of the room, as the transaction leaves it.
    Room(RoomId),
    /// These members only.
    Members(Vec<MemberId>),
}

/// The events a change publishes, in order.
#[derive(Default)]
pub(crate) struct Outbox(Vec<(Audience, Event)>);

impl Outbox {
    /// Queues `event` for `to`; it is published after the commit.
    pub fn push(&mut self, to: Audience, event: Event) {
        self.0.push((to, event));
    }
}

/// Runs `change` in one store transaction. It resolves each `Audience::Room` inside the
/// transaction after `change`, commits, then publishes in push order, still under the store's
/// lock: events reach subscribers in commit order. A refusal rolls back and publishes nothing.
pub(crate) async fn commit<T, C>(state: &State, change: C) -> Result<T, ApiError>
where
    T: Send + 'static,
    C: FnOnce(&Shared, &Connection, &mut Outbox) -> R<T> + Send + 'static,
{
    let st = state.clone();
    state
        .store
        .run(move |conn| {
            let tx = conn.transaction()?;
            let mut out = Outbox::default();
            let value = change(&st, &tx, &mut out)?;
            let mut resolved = Vec::with_capacity(out.0.len());
            for (to, event) in out.0 {
                let ids = match to {
                    Audience::Room(room) => store::room_member_ids(&tx, &room)?,
                    Audience::Members(ids) => ids,
                };
                resolved.push((ids, event));
            }
            tx.commit()?;
            for (ids, event) in &resolved {
                st.hub.publish(ids, event);
            }
            Ok(value)
        })
        .await
}
