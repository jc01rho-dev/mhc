//! Whether the user's graphical session is behind its lock screen, shared by
//! the X11 and Wayland backends. logind answers first (`LockedHint`, which
//! GNOME and KDE set); without it the session bus's
//! `org.freedesktop.ScreenSaver` does. Lockers that tell neither (swaylock and
//! similar) are not seen.

use std::time::Duration;

use senpi_desktop_core::error::{CoreResult, DesktopError};
use tokio::runtime::{Builder, Runtime};
use zbus::proxy::{CacheProperties, MethodFlags};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

/// Longest wait for one bus. The input gate asks before every action, so a
/// hung service must not stall it for long.
const PROBE_BUDGET: Duration = Duration::from_millis(500);

const LOGIND: &str = "org.freedesktop.login1";
const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
/// The caller's own session, or the user's graphical one for a caller outside
/// every session (a user service).
const OWN_SESSION: &str = "/org/freedesktop/login1/session/auto";
const OWN_USER: &str = "/org/freedesktop/login1/user/self";

/// The lock-screen probe. Each bus is connected on first use and kept; a
/// failed probe drops the connection, so a restarted bus is found again.
#[derive(Debug, Default)]
pub struct SessionLock {
    runtime: Option<Runtime>,
    system: Option<Connection>,
    session: Option<Connection>,
}

impl SessionLock {
    pub const fn new() -> Self {
        Self {
            runtime: None,
            system: None,
            session: None,
        }
    }

    /// # Errors
    /// `Internal` when neither service answers: the lock state is unknown.
    pub fn is_locked(&mut self) -> CoreResult<bool> {
        let runtime = match self.runtime.take() {
            Some(runtime) => runtime,
            None => Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| DesktopError::internal(format!("lock probe runtime: {error}")))?,
        };
        let verdict = first_answer(ask(&runtime, &mut self.system, Bus::Logind), || {
            ask(&runtime, &mut self.session, Bus::ScreenSaver)
        });
        self.runtime = Some(runtime);
        verdict
    }
}

#[derive(Debug, Clone, Copy)]
enum Bus {
    Logind,
    ScreenSaver,
}

impl Bus {
    async fn connect(self) -> zbus::Result<Connection> {
        match self {
            Self::Logind => Connection::system().await,
            Self::ScreenSaver => Connection::session().await,
        }
    }

    async fn is_locked(self, connection: &Connection) -> zbus::Result<bool> {
        match self {
            Self::Logind => locked_hint(connection).await,
            Self::ScreenSaver => screensaver_active(connection).await,
        }
    }
}

/// logind's answer decides, locked or not; the screensaver is asked only when
/// logind has none.
fn first_answer(
    logind: Result<bool, String>,
    screensaver: impl FnOnce() -> Result<bool, String>,
) -> CoreResult<bool> {
    let no_logind = match logind {
        Ok(locked) => return Ok(locked),
        Err(error) => error,
    };
    screensaver().map_err(|no_screensaver| {
        DesktopError::internal(format!(
            "the lock state is unknown (logind: {no_logind}; screensaver: {no_screensaver})"
        ))
    })
}

fn ask(runtime: &Runtime, kept: &mut Option<Connection>, bus: Bus) -> Result<bool, String> {
    // The timer must be created inside the runtime it runs on.
    let answered = runtime.block_on(async {
        tokio::time::timeout(PROBE_BUDGET, async {
            let connection = match kept.as_ref() {
                Some(connection) => connection.clone(),
                None => kept.insert(bus.connect().await?).clone(),
            };
            bus.is_locked(&connection).await
        })
        .await
    });
    let error = match answered {
        Ok(Ok(locked)) => return Ok(locked),
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("no reply within {} ms", PROBE_BUDGET.as_millis()),
    };
    *kept = None;
    Err(error)
}

/// `LockedHint` of the session on the user's screen: the caller's own session
/// when it is graphical, else the user's display session, so that a process
/// started over ssh sees the desktop's lock and not its own terminal's.
async fn locked_hint(connection: &Connection) -> zbus::Result<bool> {
    let own = proxy(
        connection,
        LOGIND,
        OWN_SESSION,
        "org.freedesktop.login1.Session",
    )
    .await?;
    let kind: zbus::Result<String> = own.get_property("Type").await;
    let own_graphical = kind.as_ref().is_ok_and(|kind| is_graphical(kind));
    if own_graphical {
        return own.get_property("LockedHint").await;
    }
    let user = proxy(connection, LOGIND, OWN_USER, "org.freedesktop.login1.User").await?;
    let (id, path): (String, OwnedObjectPath) = user.get_property("Display").await?;
    match hint_source(own_graphical, &id) {
        HintSource::Own => own.get_property("LockedHint").await,
        HintSource::Display(_) => {
            proxy(
                connection,
                LOGIND,
                path.as_str(),
                "org.freedesktop.login1.Session",
            )
            .await?
            .get_property("LockedHint")
            .await
        }
        HintSource::Screensaver => Err(zbus::Error::Failure(
            "the user has no graphical session whose LockedHint describes the screen".to_owned(),
        )),
    }
}

/// Where logind's `LockedHint` for the user's screen comes from: the caller's
/// own session only when it is graphical (never an ssh terminal), else the
/// user's display session; when the user has none, logind cannot answer and
/// the screensaver must.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintSource<'a> {
    Own,
    Display(&'a str),
    Screensaver,
}

fn hint_source(own_graphical: bool, display_id: &str) -> HintSource<'_> {
    if own_graphical {
        HintSource::Own
    } else if display_id.is_empty() {
        HintSource::Screensaver
    } else {
        HintSource::Display(display_id)
    }
}

fn is_graphical(session_type: &str) -> bool {
    matches!(session_type, "x11" | "wayland" | "mir")
}

/// An uncached logind proxy: a cached `LockedHint` would go stale, because
/// nothing reads the connection between probes.
async fn proxy(
    connection: &Connection,
    destination: &'static str,
    path: &str,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    zbus::proxy::Builder::<Proxy<'static>>::new(connection)
        .destination(destination)?
        .path(path.to_owned())?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

async fn screensaver_active(connection: &Connection) -> zbus::Result<bool> {
    // Uncached like the logind proxies: a cached proxy registers match rules
    // and calls Properties.GetAll without NoAutoStart, which would launch an
    // activatable screensaver service just to probe it.
    let screensaver = proxy(
        connection,
        SCREENSAVER,
        "/org/freedesktop/ScreenSaver",
        SCREENSAVER,
    )
    .await?;
    // A probe must not launch a screensaver.
    let active: Option<bool> = screensaver
        .call_with_flags("GetActive", MethodFlags::NoAutoStart.into(), &())
        .await?;
    active.ok_or_else(|| zbus::Error::Failure("GetActive sent no reply".to_owned()))
}

#[cfg(test)]
mod tests {
    use senpi_desktop_core::error::ErrorCode;

    use super::*;

    fn missing() -> Result<bool, String> {
        Err("no such service".to_owned())
    }

    #[test]
    fn logind_decides_without_asking_the_screensaver() {
        for locked in [true, false] {
            let verdict = first_answer(Ok(locked), || panic!("the screensaver was asked"));
            assert_eq!(verdict, Ok(locked));
        }
    }

    #[test]
    fn the_screensaver_decides_without_logind() {
        for locked in [true, false] {
            assert_eq!(first_answer(missing(), || Ok(locked)), Ok(locked));
        }
    }

    #[test]
    fn no_service_leaves_the_state_unknown() {
        let verdict = first_answer(missing(), missing);
        assert_eq!(
            verdict.map_err(|error| error.code),
            Err(ErrorCode::Internal)
        );
    }

    #[test]
    fn only_graphical_sessions_count_as_the_users_screen() {
        for (kind, graphical) in [
            ("x11", true),
            ("wayland", true),
            ("tty", false),
            ("unspecified", false),
        ] {
            assert_eq!(is_graphical(kind), graphical, "{kind}");
        }
    }

    #[test]
    fn a_terminal_session_without_a_display_asks_the_screensaver() {
        assert_eq!(hint_source(true, ""), HintSource::Own);
        assert_eq!(hint_source(true, "c2"), HintSource::Own);
        assert_eq!(hint_source(false, "c2"), HintSource::Display("c2"));
        assert_eq!(hint_source(false, ""), HintSource::Screensaver);
    }
}
