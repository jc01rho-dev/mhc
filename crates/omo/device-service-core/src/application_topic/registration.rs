use std::fmt;
use std::fs::DirBuilder;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::inbox::{
    ApplicationTopicMessage, InboxStat, MalformedInboxLine, application_topic_inbox_path,
    inbox_stat, is_application_topic, read_application_topic_inbox,
};

#[derive(Clone, Debug, PartialEq)]
pub enum ApplicationTopicEvent {
    Message(ApplicationTopicMessage),
    Malformed(MalformedInboxLine),
    ReadError(String),
}

#[derive(Debug)]
pub enum RegisterTopicError {
    InvalidTopic,
    Io(io::Error),
}

impl fmt::Display for RegisterTopicError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTopic => formatter.write_str("invalid application topic"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for RegisterTopicError {}

impl From<io::Error> for RegisterTopicError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Listeners = Arc<Mutex<Vec<Sender<ApplicationTopicEvent>>>>;

pub struct ApplicationTopicRegistration {
    topic: String,
    last_seq: Arc<AtomicU64>,
    listeners: Listeners,
    stop: Option<Sender<()>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ApplicationTopicRegistration {
    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> io::Result<Receiver<ApplicationTopicEvent>> {
        if self.worker.is_none() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "reader stopped"));
        }
        let (sender, receiver) = mpsc::channel();
        self.listeners
            .lock()
            .map_err(|_| io::Error::other("topic listeners poisoned"))?
            .push(sender);
        Ok(receiver)
    }

    pub fn stop(&mut self) -> io::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.stop_flag.store(true, Ordering::SeqCst);
        drop(self.stop.take());
        worker
            .join()
            .map_err(|_| io::Error::other("topic reader panicked"))?;
        self.listeners
            .lock()
            .map_err(|_| io::Error::other("topic listeners poisoned"))?
            .clear();
        Ok(())
    }
}

impl Drop for ApplicationTopicRegistration {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("application topic reader cleanup failed: {error}");
        }
    }
}

fn publish(listeners: &Listeners, event: ApplicationTopicEvent) -> io::Result<()> {
    listeners
        .lock()
        .map_err(|_| io::Error::other("topic listeners poisoned"))?
        .retain(|listener| listener.send(event.clone()).is_ok());
    Ok(())
}

fn register_application_topic_with_stat_hook(
    state_dir: &Path,
    topic: &str,
    after_seq: u64,
    between_stat_and_open: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> Result<
    (
        ApplicationTopicRegistration,
        Receiver<ApplicationTopicEvent>,
    ),
    RegisterTopicError,
> {
    if !is_application_topic(topic) {
        return Err(RegisterTopicError::InvalidTopic);
    }
    let path = application_topic_inbox_path(state_dir, topic);
    let inbox_dir = state_dir.join("machine").join("inbox");
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(inbox_dir)?;
    let (sender, receiver) = mpsc::channel();
    let listeners = Arc::new(Mutex::new(vec![sender]));
    let last_seq = Arc::new(AtomicU64::new(after_seq));
    let (stop, stopped) = mpsc::channel();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let worker_stop_flag = Arc::clone(&stop_flag);
    let worker_listeners = Arc::clone(&listeners);
    let worker_seq = Arc::clone(&last_seq);
    let worker = thread::spawn(move || {
        let mut offset = 0u64;
        let mut last_stat: Option<InboxStat> = None;
        let read_once = |offset: &mut u64, last_stat: &mut Option<InboxStat>| -> io::Result<()> {
            if worker_stop_flag.load(Ordering::SeqCst) {
                return Ok(());
            }
            let stat = match inbox_stat(&path)? {
                Some(stat) => stat,
                None => {
                    *offset = 0;
                    *last_stat = None;
                    return Ok(());
                }
            };
            if let Some(hook) = &between_stat_and_open {
                hook();
            }
            let rotated = stat.size < *offset
                || last_stat.as_ref().is_some_and(|last| {
                    stat.ino != 0 && last.ino != 0 && (stat.ino != last.ino || stat.dev != last.dev)
                });
            let unchanged = !rotated
                && last_stat.as_ref().is_some_and(|last| {
                    stat.size == last.size
                        && stat.mtime_ns == last.mtime_ns
                        && stat.ctime_ns == last.ctime_ns
                        && stat.ino == last.ino
                        && stat.dev == last.dev
                });
            if unchanged {
                return Ok(());
            }
            let candidate_offset = if rotated { 0 } else { *offset };
            let read = read_application_topic_inbox(&path, candidate_offset)?;
            // Only accept the read if stat and the actually opened file agree; otherwise
            // defer to the next natural tick instead of mutating offset/state now.
            if read.file_stat.as_ref() != Some(&stat) {
                return Ok(());
            }
            *offset = read.next_offset;
            *last_stat = Some(stat);
            for malformed in read.malformed {
                if worker_stop_flag.load(Ordering::SeqCst) {
                    return Ok(());
                }
                publish(
                    &worker_listeners,
                    ApplicationTopicEvent::Malformed(malformed),
                )?;
            }
            for message in read.messages {
                if worker_stop_flag.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if message.seq <= worker_seq.load(Ordering::SeqCst) {
                    continue;
                }
                worker_seq.store(message.seq, Ordering::SeqCst);
                publish(&worker_listeners, ApplicationTopicEvent::Message(message))?;
                #[cfg(test)]
                if let Some(hook) = &between_stat_and_open {
                    hook();
                }
            }
            Ok(())
        };
        loop {
            if let Err(error) = read_once(&mut offset, &mut last_stat) {
                if !worker_stop_flag.load(Ordering::SeqCst)
                    && let Err(publish_error) = publish(
                        &worker_listeners,
                        ApplicationTopicEvent::ReadError(error.to_string()),
                    )
                {
                    eprintln!("application topic reader could not report error: {publish_error}");
                }
                break;
            }
            if worker_stop_flag.load(Ordering::SeqCst) {
                break;
            }
            match stopped.recv_timeout(Duration::from_secs(1)) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    });
    Ok((
        ApplicationTopicRegistration {
            topic: topic.to_owned(),
            last_seq,
            listeners,
            stop: Some(stop),
            stop_flag,
            worker: Some(worker),
        },
        receiver,
    ))
}

pub fn register_application_topic(
    state_dir: &Path,
    topic: &str,
    after_seq: u64,
) -> Result<
    (
        ApplicationTopicRegistration,
        Receiver<ApplicationTopicEvent>,
    ),
    RegisterTopicError,
> {
    register_application_topic_with_stat_hook(state_dir, topic, after_seq, None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

    #[test]
    fn reader_does_not_commit_old_offset_when_stat_and_open_see_different_inodes() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = application_topic_inbox_path(dir.path(), "chat");
        fs::create_dir_all(path.parent().expect("parent")).expect("create inbox");
        fs::write(
            &path,
            "{\"seq\":1,\"topic\":\"chat\",\"atMs\":1,\"principal\":null,\"body\":1}\n",
        )
        .expect("seed inbox");

        let hook_invocation_count = std::sync::atomic::AtomicUsize::new(0);
        let (ready_tx, ready_rx) = mpsc::channel();
        let ready_rx = Mutex::new(ready_rx);
        let path_clone = path.clone();
        let hook = Arc::new(move || {
            let count = hook_invocation_count.fetch_add(1, Ordering::SeqCst);
            if count == 1 {
                ready_rx
                    .lock()
                    .expect("hook lock")
                    .recv_timeout(Duration::from_secs(5))
                    .expect("append signal");
                return;
            }
            if count != 2 {
                return;
            }
            let replacement = format!("{}.next", path_clone.display());
            fs::write(
                &replacement,
                "{\"seq\":2,\"topic\":\"chat\",\"atMs\":1,\"principal\":null,\"body\":2}\n",
            )
            .expect("write replacement");
            fs::rename(&replacement, &path_clone).expect("rename replacement");
        });

        let (mut registration, events) =
            register_application_topic_with_stat_hook(dir.path(), "chat", 0, Some(hook))
                .expect("register");

        // Await positive delivery of seq1 first (consumed to establish positive offset).
        let ApplicationTopicEvent::Message(message) = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("seq1 message")
        else {
            panic!("expected seq1 message");
        };
        assert_eq!(message.seq, 1);
        let mut old = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open old inbox");
        writeln!(
            old,
            "{{\"seq\":3,\"topic\":\"chat\",\"atMs\":1,\"principal\":null,\"body\":3}}"
        )
        .expect("append old inbox");
        drop(old);
        ready_tx.send(()).expect("signal append");
        let ApplicationTopicEvent::Message(message) = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("replacement message")
        else {
            panic!("expected replacement message");
        };
        assert_eq!(message.seq, 2);
        assert_eq!(registration.last_seq(), 2);

        registration.stop().expect("stop");
    }
}
