//! The signals that ask the engine to end. They end it in an orderly way: the
//! running input stops and the desktop is put back before the process exits.

use std::future::pending;
use std::io;

use tokio::sync::watch;

/// A second signal while the engine ends is the user's last word: it ends now.
#[cfg(unix)]
fn exit_on_second_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let (Ok(mut hangup), Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::hangup()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return;
    };
    tokio::spawn(async move {
        let code = tokio::select! {
            _ = hangup.recv() => 129,
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
        };
        std::process::exit(code);
    });
}

/// Whether the engine was asked to end, for everything that serves requests.
#[derive(Clone)]
pub struct Termination(watch::Receiver<bool>);

impl Termination {
    /// Listens for `SIGHUP`, `SIGINT` and `SIGTERM`. A terminal that closes
    /// sends the first to the engine as well as to its host.
    ///
    /// # Errors
    /// A signal handler could not be installed.
    #[cfg(unix)]
    pub fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};

        let mut hangup = signal(SignalKind::hangup())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let (asked, listener) = watch::channel(false);
        exit_on_second_signal();
        tokio::spawn(async move {
            tokio::select! {
                _ = hangup.recv() => {}
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            asked.send_replace(true);
        });
        Ok(Self(listener))
    }

    /// Without such signals the end of the input is what ends the engine. An
    /// ignored signal is listened for again: `nohup` no longer keeps the
    /// engine alive against a hangup.
    ///
    /// # Errors
    /// None on this platform.
    #[cfg(not(unix))]
    pub fn listen() -> io::Result<Self> {
        Ok(Self::never())
    }

    /// For a server that no signal ends.
    #[cfg(any(test, not(unix), target_os = "macos"))]
    pub fn never() -> Self {
        Self(watch::channel(false).1)
    }

    /// Resolves once the engine was asked to end.
    pub async fn requested(&mut self) {
        if self.0.wait_for(|asked| *asked).await.is_err() {
            pending::<()>().await;
        }
    }
}
