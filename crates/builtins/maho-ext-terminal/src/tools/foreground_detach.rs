use maho_pty::PtyExit;
use maho_tools::definition::AbortSignal;
pub enum ForegroundOutcome {
    Exit(PtyExit),
    Aborted,
    TimedOut,
    Detached,
}
/// Waits for one foreground command to settle, detach, time out or be aborted (upstream `runForeground`).
///
/// `on_stop` fires at the instant an abort is observed and again at the instant the timeout grace elapses — while
/// the command is still running — so the caller can tree-kill it then (senpi#7863). A kill issued only after this
/// future settles is too late for a tree snapshot: by then the shell has been reaped or has exited, its pid no
/// longer names the command, and the descendants it spawned have been reparented where no parent-chain walk can
/// reach them.
#[allow(clippy::too_many_arguments)]
pub async fn foreground_outcome<F, Fut>(
    mut exit: tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>>,
    signal: &AbortSignal,
    delay: std::time::Duration,
    timeout_grace: Option<std::time::Duration>,
    mut on_stop: F,
) -> Result<ForegroundOutcome, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = async move {
        if delay == std::time::Duration::MAX {
            std::future::pending::<()>().await;
        } else {
            tokio::time::sleep(delay).await;
        }
    };
    tokio::pin!(deadline);
    let grace = async move {
        if let Some(grace) = timeout_grace {
            tokio::time::sleep(grace).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(grace);
    loop {
        if signal.is_aborted() {
            on_stop().await;
            return Ok(ForegroundOutcome::Aborted);
        }
        if let Some(result) = exit.borrow_and_update().clone() {
            return result.map(ForegroundOutcome::Exit);
        }
        tokio::select! {biased;
            _=signal.cancelled()=>{ on_stop().await; return Ok(ForegroundOutcome::Aborted); },
            changed=exit.changed()=>{changed.map_err(|error|error.to_string())?;},
            _=&mut grace=>{
                tokio::task::yield_now().await;
                if signal.is_aborted() { on_stop().await; return Ok(ForegroundOutcome::Aborted);}
                if let Some(result)=exit.borrow_and_update().clone() {return result.map(ForegroundOutcome::Exit);}
                // Still running at the timeout: stop it now, while its tree is still walkable from its shell.
                on_stop().await;
                return Ok(ForegroundOutcome::TimedOut);
            }
            _=&mut deadline=>{
                tokio::task::yield_now().await;
                if signal.is_aborted() { on_stop().await; return Ok(ForegroundOutcome::Aborted);}
                if let Some(result)=exit.borrow_and_update().clone() {return result.map(ForegroundOutcome::Exit);}
                return Ok(ForegroundOutcome::Detached);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn already_settled_exit_and_abort_win_over_detach() {
        let (sender, exit) = tokio::sync::watch::channel(Some(Ok(PtyExit {
            exit_code: Some(0),
            cancelled: false,
            timed_out: false,
        })));
        let signal = AbortSignal::default();
        assert!(matches!(
            foreground_outcome(
                exit.clone(),
                &signal,
                std::time::Duration::ZERO,
                None,
                || async {}
            )
            .await
            .unwrap(),
            ForegroundOutcome::Exit(_)
        ));
        signal.abort();
        assert!(matches!(
            foreground_outcome(exit, &signal, std::time::Duration::ZERO, None, || async {})
                .await
                .unwrap(),
            ForegroundOutcome::Aborted
        ));
        drop(sender);
    }
    /// terminal-bash-auto-detach.test.ts "linearizes an exit exactly at the window ahead of
    /// detachment": an exit timer due at the same instant as the window wins over the detach.
    #[tokio::test(start_paused = true)]
    async fn an_exit_exactly_at_the_window_wins_over_detachment() {
        let (sender, exit) = tokio::sync::watch::channel(None);
        let window = std::time::Duration::from_secs(60);
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            sender.send_replace(Some(Ok(PtyExit {
                exit_code: Some(0),
                cancelled: false,
                timed_out: false,
            })));
            std::future::pending::<()>().await;
        });
        assert!(
            matches!(foreground_outcome(exit,&AbortSignal::default(),window,None, || async {}).await.unwrap(),ForegroundOutcome::Exit(exit) if exit.exit_code==Some(0))
        );
    }
    /// "linearizes an abort exactly at the window ahead of detachment": an abort due at the same
    /// instant as the window is the outcome, never a detach.
    #[tokio::test(start_paused = true)]
    async fn an_abort_exactly_at_the_window_wins_over_detachment() {
        let (_sender, exit) = tokio::sync::watch::channel(None);
        let window = std::time::Duration::from_secs(60);
        let signal = AbortSignal::default();
        let aborter = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            aborter.abort();
        });
        assert!(matches!(
            foreground_outcome(exit, &signal, window, None, || async {})
                .await
                .unwrap(),
            ForegroundOutcome::Aborted
        ));
    }
    #[tokio::test]
    async fn live_session_commits_detach_at_deadline() {
        let (_sender, exit) = tokio::sync::watch::channel(None);
        assert!(matches!(
            foreground_outcome(
                exit,
                &AbortSignal::default(),
                std::time::Duration::ZERO,
                None,
                || async {}
            )
            .await
            .unwrap(),
            ForegroundOutcome::Detached
        ));
    }
    #[tokio::test]
    async fn timeout_grace_releases_a_reader_that_never_settles() {
        let (_sender, exit) = tokio::sync::watch::channel(None);
        assert!(matches!(
            foreground_outcome(
                exit,
                &AbortSignal::default(),
                std::time::Duration::MAX,
                Some(std::time::Duration::ZERO),
                || async {}
            )
            .await
            .unwrap(),
            ForegroundOutcome::TimedOut
        ));
    }
    #[tokio::test]
    async fn settled_exit_and_abort_win_over_timeout_grace() {
        let (sender, exit) = tokio::sync::watch::channel(Some(Ok(PtyExit {
            exit_code: Some(0),
            cancelled: false,
            timed_out: false,
        })));
        assert!(matches!(
            foreground_outcome(
                exit,
                &AbortSignal::default(),
                std::time::Duration::MAX,
                Some(std::time::Duration::ZERO),
                || async {}
            )
            .await
            .unwrap(),
            ForegroundOutcome::Exit(_)
        ));
        let (_sender, exit) = tokio::sync::watch::channel(None);
        let signal = AbortSignal::default();
        signal.abort();
        assert!(matches!(
            foreground_outcome(
                exit,
                &signal,
                std::time::Duration::MAX,
                Some(std::time::Duration::ZERO),
                || async {}
            )
            .await
            .unwrap(),
            ForegroundOutcome::Aborted
        ));
        drop(sender);
    }
}
