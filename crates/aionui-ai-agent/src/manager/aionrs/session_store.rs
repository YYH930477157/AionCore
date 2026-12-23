//! Saved histories of aionrs conversations, one `<conversation id>/state.json` each.
//!
//! aionrs drops the oldest *created* sessions beyond its limit (20 by default) whenever it creates
//! one, and reads every saved history to find them. A conversation needs its history again after a
//! restart and after an idle close, however old it is, so the sessions are made here instead: only
//! the least recently used ones beyond a far larger limit are dropped, by their file times.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aion_agent::session::{ForkBoundary, Session, SessionManager};
use aionui_common::OnConversationDelete;
use async_trait::async_trait;
use tracing::{info, warn};

/// An hourly job that opens a conversation each time fills this in about six weeks.
const KEPT_SESSIONS: usize = 1000;

const STATE_FILE: &str = "state.json";

/// Where the histories of all aionrs conversations are kept.
pub fn session_directory(data_dir: &Path) -> PathBuf {
    data_dir.join("aionrs-sessions")
}

/// The saved sessions of a directory, for loading and saving only: creating one goes through
/// [`create_session`] and [`fork_session`].
pub(crate) fn saved_sessions(directory: &Path) -> SessionManager {
    SessionManager::new(directory.to_path_buf(), usize::MAX)
}

/// Start the saved history of a conversation that has none.
///
/// Fails when there is a file already: it could not be read, or it would have been resumed.
pub(crate) fn create_session(
    directory: &Path,
    conversation_id: &str,
    provider: &str,
    model: &str,
    cwd: &str,
) -> Result<Session, String> {
    make_session(directory, conversation_id, |empty| {
        empty
            .create(provider, model, cwd, Some(conversation_id))
            .map_err(|error| error.to_string())
    })
}

/// Copy the history of another conversation, up to `boundary`, as the start of this one.
pub(crate) fn fork_session(
    directory: &Path,
    conversation_id: &str,
    parent: &Session,
    boundary: ForkBoundary<'_>,
) -> Result<Session, String> {
    make_session(directory, conversation_id, |empty| {
        empty
            .fork_from(parent, Some(conversation_id), boundary)
            .map_err(|error| error.to_string())
    })
}

/// Let aionrs make the session in an empty folder, where it finds nothing to drop, then keep it.
fn make_session(
    directory: &Path,
    conversation_id: &str,
    make: impl FnOnce(&SessionManager) -> Result<Session, String>,
) -> Result<Session, String> {
    let folder = session_folder(directory, conversation_id)
        .ok_or_else(|| format!("'{conversation_id}' cannot name a session"))?;
    if folder.join(STATE_FILE).exists() {
        return Err(format!("Session '{conversation_id}' already exists"));
    }

    let empty = directory.join(format!(".new-{conversation_id}"));
    remove_folder(&empty).map_err(|error| error.to_string())?;
    let made = make(&SessionManager::new(empty.clone(), usize::MAX));
    if let Err(error) = remove_folder(&empty) {
        warn!(conversation_id, %error, "Failed to remove the folder a session was made in");
    }

    let session = made?;
    saved_sessions(directory)
        .save(&session)
        .map_err(|error| error.to_string())?;
    drop_least_recently_used(directory, KEPT_SESSIONS);
    Ok(session)
}

/// aionrs names the folder after the id when it has only these characters, as conversation ids do.
fn session_folder(directory: &Path, conversation_id: &str) -> Option<PathBuf> {
    let plain = !conversation_id.is_empty()
        && conversation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    plain.then(|| directory.join(conversation_id))
}

/// Best effort: a session that stays costs disk space only.
fn drop_least_recently_used(directory: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut sessions: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let saved = fs::metadata(entry.path().join(STATE_FILE)).ok()?;
            Some((saved.modified().ok()?, entry.path()))
        })
        .collect();
    let extra = sessions.len().saturating_sub(keep);
    if extra == 0 {
        return;
    }

    sessions.sort();
    for (_, folder) in sessions.into_iter().take(extra) {
        if let Err(error) = remove_folder(&folder) {
            warn!(folder = %folder.display(), %error, "Failed to drop an old aionrs session");
        }
    }
    info!(dropped = extra, keep, "Dropped the least recently used aionrs sessions");
}

fn remove_folder(folder: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Deletes the saved history together with its conversation.
pub struct AionrsSessionDeleteHook {
    directory: PathBuf,
}

impl AionrsSessionDeleteHook {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            directory: session_directory(data_dir),
        }
    }
}

#[async_trait]
impl OnConversationDelete for AionrsSessionDeleteHook {
    async fn on_conversation_deleted(&self, _user_id: &str, conversation_id: &str) {
        let Some(folder) = session_folder(&self.directory, conversation_id) else {
            return;
        };
        if let Err(error) = remove_folder(&folder) {
            warn!(conversation_id, %error, "Failed to delete the saved history of a deleted conversation");
        }
    }
}

#[cfg(test)]
#[path = "session_store_test.rs"]
mod session_store_test;
