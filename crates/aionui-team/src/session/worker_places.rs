//! Places for working members.
//!
//! `max_concurrent_workers` caps how many members (experts and the verifier, never the lead)
//! work at once, so a rate-limited relay or local model does not drop requests. A member takes a
//! place when it passes the gate, before its turn starts, and gives it back when that turn ends.
//! The gate used to count only turns that had already started. When the lead dispatched several
//! tasks in one turn, every woken member checked before any of them had started, so they all
//! passed together.

use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct WorkerPlaces {
    taken: Mutex<HashSet<String>>,
}

impl WorkerPlaces {
    /// Takes a place for `slot_id`, unless others already hold `limit` places. A member that
    /// holds a place keeps it. Without a limit the place is still recorded, so a limit set while
    /// the team runs counts the members already working.
    pub(crate) fn try_take(&self, slot_id: &str, limit: Option<u32>) -> bool {
        let mut taken = self.taken.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if taken.contains(slot_id) {
            return true;
        }
        if let Some(limit) = limit
            && taken.len() >= usize::try_from(limit).unwrap_or(usize::MAX)
        {
            return false;
        }
        taken.insert(slot_id.to_owned());
        true
    }

    /// Gives back `slot_id`'s place. Returns whether it held one.
    pub(crate) fn give_back(&self, slot_id: &str) -> bool {
        self.taken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(slot_id)
    }

    #[cfg(test)]
    pub(crate) fn holders(&self) -> Vec<String> {
        let mut holders: Vec<String> = self
            .taken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect();
        holders.sort();
        holders
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_run_out_at_the_limit_and_come_back_when_given_back() {
        let places = WorkerPlaces::default();
        assert!(places.try_take("alarm", Some(2)));
        assert!(places.try_take("display", Some(2)));
        assert!(!places.try_take("verifier", Some(2)), "a third member waits");
        assert!(places.try_take("alarm", Some(2)), "a holder keeps its place");

        assert!(places.give_back("display"));
        assert!(!places.give_back("display"));
        assert!(places.try_take("verifier", Some(2)));
        assert_eq!(places.holders(), vec!["alarm", "verifier"]);
    }

    #[test]
    fn without_a_limit_places_are_recorded_for_a_limit_set_later() {
        let places = WorkerPlaces::default();
        assert!(places.try_take("alarm", None));
        assert!(places.try_take("display", None));
        assert!(!places.try_take("verifier", Some(2)));
        assert!(
            !places.try_take("verifier", Some(1)),
            "a lowered limit takes no place away"
        );
        assert_eq!(places.holders(), vec!["alarm", "display"]);
    }
}
