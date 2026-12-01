//! One wake per teammate turn.
//!
//! A teammate often sends several messages in one turn: a report, then "one
//! more thing", then another addition. Each used to wake an idle recipient on
//! arrival, so the lead (or the verifier) answered the first piece, then the
//! next, and the replies woke the teammate for more additions. While a
//! teammate sender is still in its turn, its recipients' wakes now wait for
//! that turn to end (at most [`TURN_WAKE_DEFER_MAX`]), and each recipient gets
//! the turn's messages together in one turn. The lead's own messages are not
//! held: when it dispatches work, the experts start at once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing::debug;

use super::TeamSession;

/// The longest a recipient waits for a sender that is still in its turn. A
/// long turn still gets its early messages through, just not one wake per
/// message.
#[cfg(not(test))]
pub(crate) const TURN_WAKE_DEFER_MAX: Duration = Duration::from_secs(60);
#[cfg(test)]
pub(crate) const TURN_WAKE_DEFER_MAX: Duration = Duration::from_millis(800);

/// The wakes one sender's turn holds back, and the token of its fallback timer.
struct Hold {
    recipients: Vec<String>,
    token: u64,
}

/// Wakes held back per sender slot.
#[derive(Default)]
pub(crate) struct DeferredWakes {
    next_token: AtomicU64,
    by_sender: Mutex<HashMap<String, Hold>>,
}

impl DeferredWakes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Hold>> {
        self.by_sender.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take(&self, sender: &str) -> Vec<String> {
        self.lock()
            .remove(sender)
            .map(|hold| hold.recipients)
            .unwrap_or_default()
    }

    fn take_if_token(&self, sender: &str, token: u64) -> Vec<String> {
        let mut holds = self.lock();
        match holds.get(sender) {
            Some(hold) if hold.token == token => holds.remove(sender).map(|hold| hold.recipients).unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

impl TeamSession {
    /// Holds back `to_slot_id`'s wake for a message from `from_slot_id` while
    /// that teammate is still in its turn. Returns true when the wake was
    /// deferred; the caller then must not notify the recipient itself.
    pub(crate) fn defer_wake_until_sender_turn_ends(&self, from_slot_id: &str, to_slot_id: &str) -> bool {
        let sender_in_turn = self
            .work_coordinator
            .slot_snapshot(from_slot_id)
            .is_some_and(|slot| slot.active_batch.is_some());
        if !sender_in_turn {
            return false;
        }
        let token = {
            let mut holds = self.deferred_wakes.lock();
            if let Some(hold) = holds.get_mut(from_slot_id) {
                // This turn's hold and its fallback timer already exist.
                if !hold.recipients.iter().any(|recipient| recipient == to_slot_id) {
                    hold.recipients.push(to_slot_id.to_owned());
                }
                return true;
            }
            let token = self.deferred_wakes.next_token.fetch_add(1, Ordering::Relaxed);
            holds.insert(
                from_slot_id.to_owned(),
                Hold {
                    recipients: vec![to_slot_id.to_owned()],
                    token,
                },
            );
            token
        };
        debug!(
            team_id = %self.team.id,
            from_slot_id,
            to_slot_id,
            "recipient wake held until the sender's turn ends"
        );
        let holds = Arc::clone(&self.deferred_wakes);
        let loops = Arc::clone(&self.event_loops);
        let sender = from_slot_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(TURN_WAKE_DEFER_MAX).await;
            for recipient in holds.take_if_token(&sender, token) {
                loops.notify(&recipient);
            }
        });
        true
    }

    /// Called when `slot_id`'s turn ends: wakes every recipient it held back.
    pub(crate) fn release_deferred_wakes(&self, slot_id: &str) {
        for recipient in self.deferred_wakes.take(slot_id) {
            self.event_loops.notify(&recipient);
        }
    }
}
