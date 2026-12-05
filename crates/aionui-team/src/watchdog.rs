use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use aionui_api_types::{TeamGuardrailSource, TeamWatchdogAlertKind, TeamWatchdogAlertPayload};
use aionui_common::{TimestampMs, generate_id, now_ms};
use aionui_db::models::{MailboxMessageRow, TeamTaskRow};

const PING_PONG_WINDOW_MS: i64 = 2 * 60_000;
const PING_PONG_THRESHOLD: usize = 4;

/// Per-session Deacon watchdog deduplication tracker.
#[derive(Default)]
pub struct DeaconWatchdogState {
    emitted_ids: Mutex<HashSet<String>>,
}

impl DeaconWatchdogState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `dedup_key` as emitted; returns `true` only on the first emission.
    pub fn claim_once(&self, dedup_key: &str) -> bool {
        self.emitted_ids
            .lock()
            .map(|mut set| set.insert(dedup_key.to_owned()))
            .unwrap_or(false)
    }
}

/// Detects rapid back-and-forth mailbox ping-pong loops between two agents
/// (`>= 4` alternating messages within 2 minutes) with no intervening task activity.
pub fn detect_ping_pong_loops(
    team_id: &str,
    messages: &[MailboxMessageRow],
    tasks: &[TeamTaskRow],
    now: TimestampMs,
) -> Vec<(String, TeamWatchdogAlertPayload)> {
    if messages.len() < PING_PONG_THRESHOLD {
        return Vec::new();
    }
    let cutoff = now - PING_PONG_WINDOW_MS;
    let mut recent: Vec<&MailboxMessageRow> = messages
        .iter()
        .filter(|m| {
            m.created_at >= cutoff
                && m.created_at <= now + 5_000
                && m.msg_type == "message"
                && !m.from_agent_id.is_empty()
                && !m.to_agent_id.is_empty()
                && m.from_agent_id != "user"
                && m.to_agent_id != "user"
                && m.to_agent_id != "*"
                && m.from_agent_id != m.to_agent_id
        })
        .collect();
    recent.sort_by_key(|m| m.created_at);

    let mut by_pair: HashMap<String, Vec<&MailboxMessageRow>> = HashMap::new();
    for msg in recent {
        let mut pair = [msg.from_agent_id.as_str(), msg.to_agent_id.as_str()];
        pair.sort_unstable();
        let key = format!("{}::{}", pair[0], pair[1]);
        by_pair.entry(key).or_default().push(msg);
    }

    let mut alerts = Vec::new();
    for (pair_key, pair_msgs) in by_pair {
        if pair_msgs.len() < PING_PONG_THRESHOLD {
            continue;
        }
        let first_msg = pair_msgs[0];
        let last_msg = pair_msgs[pair_msgs.len() - 1];
        let had_task_progress = tasks.iter().any(|t| {
            (t.created_at > first_msg.created_at && t.created_at <= last_msg.created_at)
                || (t.updated_at > first_msg.created_at && t.updated_at <= last_msg.created_at)
        });
        if had_task_progress {
            continue;
        }

        let mut alternations = 0usize;
        for window in pair_msgs.windows(2) {
            if window[0].from_agent_id != window[1].from_agent_id {
                alternations += 1;
            }
        }
        if alternations < 2 {
            continue;
        }

        let dedup_key = format!("pingpong:{pair_key}:{}", first_msg.id);
        let payload = TeamWatchdogAlertPayload {
            id: format!("wd-{}", generate_id()),
            team_id: team_id.to_owned(),
            slot_id: last_msg.from_agent_id.clone(),
            peer_slot_id: Some(last_msg.to_agent_id.clone()),
            kind: TeamWatchdogAlertKind::PingPong,
            detail: format!("{} rapid alternating exchanges without task progress", pair_msgs.len()),
            count: u32::try_from(pair_msgs.len()).unwrap_or(u32::MAX),
            paused: false,
            source: TeamGuardrailSource::Backend,
            created_at: last_msg.created_at,
        };
        alerts.push((dedup_key, payload));
    }
    alerts
}

/// Builds an `idle_polling` watchdog alert payload.
pub fn build_idle_polling_alert(
    team_id: &str,
    slot_id: &str,
    consecutive_turns: u32,
    paused: bool,
) -> TeamWatchdogAlertPayload {
    TeamWatchdogAlertPayload {
        id: format!("wd-{}", generate_id()),
        team_id: team_id.to_owned(),
        slot_id: slot_id.to_owned(),
        peer_slot_id: None,
        kind: TeamWatchdogAlertKind::IdlePolling,
        detail: format!("{consecutive_turns} consecutive polling-only turns without new work"),
        count: consecutive_turns,
        paused,
        source: TeamGuardrailSource::Backend,
        created_at: now_ms(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, from: &str, to: &str, created_at: i64) -> MailboxMessageRow {
        MailboxMessageRow {
            id: id.into(),
            team_id: "t1".into(),
            to_agent_id: to.into(),
            from_agent_id: from.into(),
            msg_type: "message".into(),
            content: "ping".into(),
            summary: None,
            files: None,
            read: true,
            created_at,
        }
    }

    fn task(id: &str, ts: i64) -> TeamTaskRow {
        TeamTaskRow {
            id: id.into(),
            team_id: "t1".into(),
            subject: "Work".into(),
            description: None,
            status: "in_progress".into(),
            owner: Some("a1".into()),
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[test]
    fn detects_alternating_ping_pong_and_resets_on_task_progress() {
        let now = 100_000;
        let msgs = vec![
            msg("m1", "lead", "alarm", now - 40_000),
            msg("m2", "alarm", "lead", now - 30_000),
            msg("m3", "lead", "alarm", now - 20_000),
            msg("m4", "alarm", "lead", now - 10_000),
        ];

        let alerts = detect_ping_pong_loops("t1", &msgs, &[], now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].1.kind, TeamWatchdogAlertKind::PingPong);
        assert_eq!(alerts[0].1.slot_id, "alarm");
        assert_eq!(alerts[0].1.peer_slot_id.as_deref(), Some("lead"));

        // Intervening task update suppresses the loop alert.
        let suppressed = detect_ping_pong_loops("t1", &msgs, &[task("tk1", now - 25_000)], now);
        assert!(suppressed.is_empty());
    }
}
