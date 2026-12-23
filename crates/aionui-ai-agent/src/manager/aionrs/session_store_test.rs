use std::time::Duration;

use aion_types::message::{ContentBlock, Message, Role};

use super::*;

fn create(directory: &Path, id: &str) -> Session {
    create_session(directory, id, "openai", "test-model", "/tmp").expect("session created")
}

fn say(directory: &Path, mut session: Session, text: &str) {
    session
        .messages
        .push(Message::new(Role::User, vec![ContentBlock::Text { text: text.into() }]));
    saved_sessions(directory).save(&session).expect("session saved");
}

/// Pretend the session was last used this long ago.
fn used(directory: &Path, id: &str, ago: Duration) {
    fs::File::options()
        .write(true)
        .open(directory.join(id).join(STATE_FILE))
        .and_then(|file| file.set_modified(SystemTime::now() - ago))
        .expect("file time set");
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_history_survives_far_more_new_conversations_than_aionrs_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let first = create(dir.path(), "first");
    say(dir.path(), first, "hello");

    for index in 0..30 {
        create(dir.path(), &format!("scan-{index}"));
    }

    let loaded = saved_sessions(dir.path()).load("first").expect("history still there");
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(names(dir.path()).len(), 31, "nothing else is left in the folder");
}

#[test]
fn the_least_recently_used_sessions_are_dropped_not_the_oldest_ones() {
    let dir = tempfile::tempdir().unwrap();
    for id in ["oldest", "middle", "newest"] {
        create(dir.path(), id);
    }
    used(dir.path(), "oldest", Duration::from_secs(10));
    used(dir.path(), "middle", Duration::from_secs(1000));
    used(dir.path(), "newest", Duration::from_secs(100));

    drop_least_recently_used(dir.path(), 2);

    assert_eq!(names(dir.path()), ["newest", "oldest"]);
}

#[test]
fn a_file_that_cannot_be_read_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("conv");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(STATE_FILE), "not json").unwrap();

    let error = create_session(dir.path(), "conv", "openai", "test-model", "/tmp").unwrap_err();

    assert!(error.contains("already exists"), "{error}");
    assert_eq!(fs::read_to_string(folder.join(STATE_FILE)).unwrap(), "not json");
}

#[test]
fn an_id_that_is_a_path_makes_no_session() {
    let dir = tempfile::tempdir().unwrap();
    for id in ["", "..", "a/b", "a\\b"] {
        let error = create_session(dir.path(), id, "openai", "test-model", "/tmp").unwrap_err();
        assert!(error.contains("cannot name a session"), "{id}: {error}");
    }
}

#[tokio::test]
async fn deleting_a_conversation_deletes_its_history_only() {
    let data = tempfile::tempdir().unwrap();
    let directory = session_directory(data.path());
    create(&directory, "gone");
    create(&directory, "kept");
    let hook = AionrsSessionDeleteHook::new(data.path());

    hook.on_conversation_deleted("user", "gone").await;
    hook.on_conversation_deleted("user", "never-an-aionrs-one").await;
    hook.on_conversation_deleted("user", "..").await;

    assert_eq!(names(&directory), ["kept"]);
}
