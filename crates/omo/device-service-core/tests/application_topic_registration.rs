use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::Duration;

use device_service_core::application_topic::{
    ApplicationTopicEvent, RegisterTopicError, application_topic_inbox_path,
    register_application_topic,
};

fn line(seq: u64) -> String {
    topic_line("chat", seq)
}

fn topic_line(topic: &str, seq: u64) -> String {
    format!(
        "{{\"seq\":{seq},\"topic\":\"{topic}\",\"atMs\":1,\"principal\":null,\"body\":{seq}}}\n"
    )
}

#[test]
fn reader_resumes_history_and_delivers_appends_to_each_listener() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = application_topic_inbox_path(dir.path(), "chat");
    fs::create_dir_all(path.parent().expect("parent")).expect("create inbox");
    fs::write(&path, format!("{}{}{}", line(1), line(2), line(3))).expect("seed inbox");
    let (mut registration, first) =
        register_application_topic(dir.path(), "chat", 1).expect("register");
    for expected in [2, 3] {
        let ApplicationTopicEvent::Message(message) = first
            .recv_timeout(Duration::from_secs(5))
            .expect("history message")
        else {
            panic!("expected a message");
        };
        assert_eq!(message.seq, expected);
    }
    let second = registration.subscribe().expect("subscribe");
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open inbox");
    file.write_all(line(4).as_bytes()).expect("append");
    drop(file);
    for listener in [&first, &second] {
        let ApplicationTopicEvent::Message(message) = listener
            .recv_timeout(Duration::from_secs(5))
            .expect("new message")
        else {
            panic!("expected a message");
        };
        assert_eq!(message.seq, 4);
    }
    assert_eq!(registration.last_seq(), 4);
    registration.stop().expect("stop");
}

#[test]
fn invalid_topic_is_refused_without_creating_an_inbox() {
    let dir = tempfile::tempdir().expect("temporary directory");
    assert!(matches!(
        register_application_topic(dir.path(), "../escape", 0),
        Err(RegisterTopicError::InvalidTopic)
    ));
    assert!(!dir.path().join("machine").exists());
}

#[test]
fn reader_does_not_modify_legacy_registration_records() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let records = dir.path().join("machine").join("topic-registrations");
    fs::create_dir_all(&records).expect("create legacy directory");
    let legacy = records.join("chat.json");
    fs::write(&legacy, b"{\"id\":\"legacy\"}").expect("seed legacy record");
    let (mut registration, _events) =
        register_application_topic(dir.path(), "chat", 0).expect("register");
    registration.stop().expect("stop");
    assert_eq!(
        fs::read(&legacy).expect("read legacy record"),
        b"{\"id\":\"legacy\"}"
    );
}

#[test]
fn reader_delivers_the_first_message_when_the_inbox_is_created_later() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (mut registration, events) =
        register_application_topic(dir.path(), "chat", 0).expect("register");
    let path = application_topic_inbox_path(dir.path(), "chat");
    fs::write(path, line(1)).expect("create inbox");
    let ApplicationTopicEvent::Message(message) = events
        .recv_timeout(Duration::from_secs(5))
        .expect("first message")
    else {
        panic!("expected a message");
    };
    assert_eq!(message.seq, 1);
    registration.stop().expect("stop");
}

#[test]
fn reader_resumes_after_an_inbox_is_replaced_by_a_shorter_file() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = application_topic_inbox_path(dir.path(), "chat");
    fs::create_dir_all(path.parent().expect("parent")).expect("create inbox");
    fs::write(&path, format!("{}{}{}", line(1), line(2), line(3))).expect("seed inbox");
    let (mut registration, events) =
        register_application_topic(dir.path(), "chat", 0).expect("register");
    for expected in [1, 2, 3] {
        let ApplicationTopicEvent::Message(message) = events
            .recv_timeout(Duration::from_secs(5))
            .expect("history message")
        else {
            panic!("expected a message");
        };
        assert_eq!(message.seq, expected);
    }
    fs::write(&path, line(4)).expect("replace inbox");
    let ApplicationTopicEvent::Message(message) = events
        .recv_timeout(Duration::from_secs(5))
        .expect("replacement message")
    else {
        panic!("expected a message");
    };
    assert_eq!(message.seq, 4);
    registration.stop().expect("stop");
}

#[test]
fn reader_resets_offset_when_inbox_is_atomically_replaced_by_a_same_size_file() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = application_topic_inbox_path(dir.path(), "chat");
    fs::create_dir_all(path.parent().expect("parent")).expect("create inbox");
    let first = line(1);
    let second = line(2);
    assert_eq!(
        first.len(),
        second.len(),
        "the replacement must be the same byte size so size-only detection misses it"
    );
    fs::write(&path, &first).expect("seed inbox");
    let (mut registration, events) =
        register_application_topic(dir.path(), "chat", 0).expect("register");

    let ApplicationTopicEvent::Message(message) = events
        .recv_timeout(Duration::from_secs(5))
        .expect("seq 1 before rotation")
    else {
        panic!("expected a message");
    };
    assert_eq!(message.seq, 1);

    // Atomically swap in a same-size file carrying a new inode via rename(2). The old
    // size-only check saw size == offset and skipped the read; (dev, ino) rotation
    // detection must reset the offset to 0 so seq 2 is read from the replacement.
    let replacement = format!("{}.next", path.display());
    fs::write(&replacement, &second).expect("write replacement inbox");
    fs::rename(&replacement, &path).expect("atomically rename replacement over inbox");

    let ApplicationTopicEvent::Message(message) = events
        .recv_timeout(Duration::from_secs(5))
        .expect("seq 2 after same-size atomic replacement")
    else {
        panic!("expected a message");
    };
    assert_eq!(message.seq, 2);
    assert_eq!(registration.last_seq(), 2);
    registration.stop().expect("stop");
}

#[test]
fn idle_topic_keeps_receiving_its_own_messages_amid_busy_sibling_appends() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let idle_path = application_topic_inbox_path(dir.path(), "idle");
    fs::create_dir_all(idle_path.parent().expect("parent")).expect("create inbox");
    fs::write(&idle_path, topic_line("idle", 1)).expect("seed idle inbox");

    // after_seq = 1: the seeded seq 1 was already consumed and must not be re-delivered.
    let (mut idle_registration, idle_events) =
        register_application_topic(dir.path(), "idle", 1).expect("register idle topic");

    // A busy sibling inbox receives a storm of appends, with no worker registered for it.
    // In the fork each topic owns its own polling thread and file, so busy writes never
    // wake or disturb the idle reader (the upstream fs.watch filename-filter concern).
    let busy_path = application_topic_inbox_path(dir.path(), "busy");
    for seq in 1..=50u64 {
        let mut busy_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&busy_path)
            .expect("open busy inbox");
        busy_file
            .write_all(topic_line("busy", seq).as_bytes())
            .expect("append busy line");
    }

    // The idle topic still receives its own later message exactly once.
    let mut idle_file = OpenOptions::new()
        .append(true)
        .open(&idle_path)
        .expect("open idle inbox");
    idle_file
        .write_all(topic_line("idle", 2).as_bytes())
        .expect("append idle line");
    drop(idle_file);

    let ApplicationTopicEvent::Message(message) = idle_events
        .recv_timeout(Duration::from_secs(5))
        .expect("idle topic seq 2")
    else {
        panic!("expected a message");
    };
    assert_eq!(message.seq, 2);
    assert_eq!(message.topic, "idle");
    assert_eq!(idle_registration.last_seq(), 2);
    idle_registration.stop().expect("stop");
}
