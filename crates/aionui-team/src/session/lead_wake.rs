//! One lead wake per teammate turn.
//!
//! A teammate often sends the lead several messages in one turn: a report, then
//! "one more thing", then another addition. Each used to wake an idle lead on
//! arrival, so the lead answered the first piece, then the next, and its replies
//! woke the teammate for more additions. While the sender is still in its turn,
//! the lead's wake now waits for that turn to end (at most
//! [`LEAD_WAKE_DEFER_MAX`]), and the lead gets the turn's messages together.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing::debug;

use super::TeamSession;

/// The longest a lead waits for a sender that is still in its turn. A long turn
/// still gets its early messages through, just not one wake per message.
#[cfg(not(test))]
pub(crate) const LEAD_WAKE_DEFER_MAX: Duration = Duration::from_secs(60);
#[cfg(test)]
pub(crate) const LEAD_WAKE_DEFER_MAX: Duration = Duration::from_millis(800);

/// Lead wakes held back per sender: the lead to wake and the token of the
/// fallback timer that belongs to this hold.
#[derive(Default)]
pub(crate) struct DeferredLeadWakes {
    next_token: AtomicU64,
    by_sender: Mutex<HashMap<String, (String, u64)>>,
}

impl DeferredLeadWakes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, u64)>> {
        self.by_sender.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take(&self, sender: &str) -> Option<String> {
        self.lock().remove(sender).map(|(lead, _)| lead)
    }

    fn take_if_token(&self, sender: &str, token: u64) -> Option<String> {
        let mut holds = self.lock();
        match holds.get(sender) {
            Some((_, held)) if *held == token => holds.remove(sender).map(|(lead, _)| lead),
            _ => None,
        }
    }
}

impl TeamSession {
    /// Holds back the lead's wake for a message from `from_slot_id` while that
    /// teammate is still in its turn. Returns true when the wake was deferred;
    /// the caller then must not notify the lead itself.
    pub(crate) fn defer_lead_wake(&self, from_slot_id: &str, lead_slot_id: &str) -> bool {
        let sender_in_turn = self
            .work_coordinator
            .slot_snapshot(from_slot_id)
            .is_some_and(|slot| slot.active_batch.is_some());
        if !sender_in_turn {
            return false;
        }
        let token = {
            let mut holds = self.deferred_lead_wakes.lock();
            if holds.contains_key(from_slot_id) {
                // This turn's hold and its fallback timer already exist.
                return true;
            }
            let token = self.deferred_lead_wakes.next_token.fetch_add(1, Ordering::Relaxed);
            holds.insert(from_slot_id.to_owned(), (lead_slot_id.to_owned(), token));
            token
        };
        debug!(
            team_id = %self.team.id,
            from_slot_id,
            lead_slot_id,
            "lead wake held until the sender's turn ends"
        );
        let holds = Arc::clone(&self.deferred_lead_wakes);
        let loops = Arc::clone(&self.event_loops);
        let sender = from_slot_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(LEAD_WAKE_DEFER_MAX).await;
            if let Some(lead) = holds.take_if_token(&sender, token) {
                loops.notify(&lead);
            }
        });
        true
    }

    /// Called when `slot_id`'s turn ends: wakes the lead it held back, if any.
    pub(crate) fn release_deferred_lead_wake(&self, slot_id: &str) {
        if let Some(lead) = self.deferred_lead_wakes.take(slot_id) {
            self.event_loops.notify(&lead);
        }
    }
}
