pub struct IdleSession {
    pub session_id: String,
    pub open: bool,
    pub busy: bool,
    pub last_command_at: f64,
}
pub struct IdleSweep {
    pub evict: Vec<String>,
    pub exit: bool,
}
/// How often a draining host re-checks whether the work it is waiting for has settled
/// (senpi `SessionCommandRouter`'s `DRAIN_SWEEP_MS`).
pub const DRAIN_SWEEP_MS: u64 = 50;
/// What one drain pass should do next (senpi `beginDrain`/`sweepDrain`).
#[derive(Debug, PartialEq, Eq)]
pub enum DrainStep {
    Idle,
    Sweep,
    Exit,
}
/// The drain gate a shared host keeps while parking itself for a generation handoff. Pure: the
/// host supplies the occupancy numbers and the gate decides whether to sweep again or leave.
#[derive(Default)]
pub struct HandoffDrain {
    draining: bool,
    exit_requested: bool,
    /// When this generation began its handoff drain, on the host's own clock; the preflight deadline
    /// counts from here (senpi `RouterContext.drainStartedAt`, senpi#8061).
    drain_started_at: Option<f64>,
    /// How long a drain waits on a prompt still in preflight before it fails that prompt and parks the
    /// session (senpi `RouterContext.handoffGraceMs`). Unset until a drain resolves it: a drain begun without one
    /// never abandons a preflight.
    grace_ms: Option<f64>,
    retire_ms: Option<f64>,
}
impl HandoffDrain {
    pub fn begin(&mut self) {
        self.begin_at(crate::connection_handler::now_ms());
    }
    /// [`HandoffDrain::begin`] on the caller's clock, so a drain and its deadline share one time base.
    pub fn begin_at(&mut self, now: f64) {
        self.draining = true;
        self.drain_started_at.get_or_insert(now);
    }
    pub fn is_draining(&self) -> bool {
        self.draining
    }
    /// Whether a sweep has already found the host empty and asked it to leave. Only a sweep sets it, never
    /// `begin` or `close`, so a test can tell a drain that ran from admission that was merely closed.
    #[cfg(test)]
    pub(crate) fn exit_requested(&self) -> bool {
        self.exit_requested
    }
    /// Closes admission and answers whether it was already closed, in one step under the drain lock.
    pub fn close(&mut self) -> bool {
        std::mem::replace(&mut self.draining, true)
    }
    /// Reopens admission that a [`Self::close`] shut for a drain that was refused after all.
    pub fn reopen(&mut self) {
        self.draining = false;
        // A later drain counts its grace from its own start, not from the one this refused drain began.
        self.drain_started_at = None;
    }
    /// The grace this drain waits on a prompt in preflight (senpi `handoffGraceMs`).
    pub fn set_grace_ms(&mut self, grace_ms: f64) {
        self.grace_ms = Some(grace_ms);
    }
    /// The retirement deadline the supervisor applies to this drain (senpi#8511 `handoffRetireMs`).
    pub fn set_retire_ms(&mut self, retire_ms: f64) {
        self.retire_ms = Some(retire_ms);
    }
    /// Whether this drain has run for its whole handoff grace (senpi `pastHandoffGrace`, senpi#8514).
    pub fn past_grace(&self, now: f64) -> bool {
        self.draining
            && matches!((self.grace_ms, self.drain_started_at), (Some(grace), Some(started)) if now - started >= grace)
    }
    /// Whether the drain has waited the whole handoff grace (senpi#8061).
    pub fn preflight_overdue(&self, now: f64) -> bool {
        self.past_grace(now)
    }
    /// senpi#8514 `abandonOverduePreflights`: a preflight first seen at `since` is overdue after its
    /// own grace, or for every preflight once the drain is one grace short of its retirement deadline.
    pub fn preflight_overdue_since(&self, since: f64, now: f64) -> bool {
        let Some((retiring, grace)) = self.preflight_overdue_check(now) else {
            return false;
        };
        retiring || now - since >= grace
    }
    /// Snapshot `(retiring, grace)` for lock-free per-preflight overdue checks.
    pub fn preflight_overdue_check(&self, now: f64) -> Option<(bool, f64)> {
        let (true, Some(grace), Some(started)) =
            (self.draining, self.grace_ms, self.drain_started_at)
        else {
            return None;
        };
        let retiring = self
            .retire_ms
            .is_some_and(|retire| now - started >= retire - grace);
        Some((retiring, grace))
    }
    /// Park what has settled, and exit once the host holds nothing. A busy accepted open
    /// (`active_open`) blocks the pass, exactly as senpi's `activeRequests.has(undefined)` guard
    /// does; a non-empty registry, an in-flight park, or a prompt still in preflight (senpi's
    /// `pendingPrompts`) keeps sweeping (senpi#8057).
    pub fn step(
        &mut self,
        active_open: bool,
        registry_size: usize,
        handoff_parks: usize,
        preflights: usize,
    ) -> DrainStep {
        if !self.draining {
            return DrainStep::Idle;
        }
        if active_open {
            return DrainStep::Sweep;
        }
        if registry_size > 0 || handoff_parks > 0 || preflights > 0 {
            return DrainStep::Sweep;
        }
        if self.exit_requested {
            return DrainStep::Exit;
        }
        self.exit_requested = true;
        DrainStep::Exit
    }
}
#[cfg(test)]
mod drain_tests {
    use super::*;
    #[test]
    fn drain_waits_for_settled_work_then_exits_once() {
        let mut drain = HandoffDrain::default();
        assert_eq!(drain.step(false, 0, 0, 0), DrainStep::Idle);
        drain.begin();
        assert_eq!(drain.step(true, 1, 0, 0), DrainStep::Sweep);
        assert_eq!(drain.step(false, 1, 0, 0), DrainStep::Sweep);
        assert_eq!(drain.step(false, 0, 1, 0), DrainStep::Sweep);
        assert_eq!(drain.step(false, 0, 0, 0), DrainStep::Exit);
        assert_eq!(drain.step(false, 0, 0, 0), DrainStep::Exit);
    }
    /// senpi#8057: a prompt the host acknowledged whose preflight has not started the turn is still in
    /// flight, so the drain neither parks its session nor leaves the generation.
    #[test]
    fn an_unstarted_prompt_preflight_holds_the_drain_open() {
        let mut drain = HandoffDrain::default();
        drain.begin_at(1_000.);
        assert_eq!(drain.step(false, 1, 0, 1), DrainStep::Sweep);
        assert_eq!(drain.step(false, 0, 0, 1), DrainStep::Sweep);
        assert_eq!(drain.step(false, 0, 0, 0), DrainStep::Exit);
    }
    /// senpi#8061: the deadline counts from the drain's own start, and only once the whole grace passed.
    #[test]
    fn a_preflight_is_overdue_only_after_the_grace_from_the_drain_start() {
        let mut drain = HandoffDrain::default();
        drain.set_grace_ms(2_000.);
        assert!(!drain.preflight_overdue(10_000.), "no drain, no deadline");
        drain.begin_at(1_000.);
        drain.begin_at(5_000.);
        assert!(
            !drain.preflight_overdue(2_999.),
            "the first start is the base"
        );
        assert!(drain.preflight_overdue(3_000.));
    }
    /// A drain that never resolved a grace abandons nothing, and a refused drain's reopening forgets its start so the
    /// next drain counts its own grace from its own start.
    #[test]
    fn an_unset_grace_abandons_nothing_and_a_reopened_drain_forgets_its_start() {
        let mut drain = HandoffDrain::default();
        drain.begin_at(1_000.);
        assert!(
            !drain.preflight_overdue(1_000_000.),
            "no grace, no deadline"
        );
        drain.set_grace_ms(10.);
        assert!(drain.preflight_overdue(1_010.));
        drain.reopen();
        drain.begin_at(5_000.);
        assert!(
            !drain.preflight_overdue(5_009.),
            "counted from the new start"
        );
        assert!(drain.preflight_overdue(5_010.));
    }
    #[test]
    fn per_preflight_age_uses_own_grace_and_caps_one_grace_before_retirement() {
        let mut drain = HandoffDrain::default();
        drain.set_grace_ms(1_000.);
        drain.set_retire_ms(3_000.);
        drain.begin_at(10_000.);
        assert!(!drain.past_grace(10_999.));
        assert!(drain.past_grace(11_000.));
        // Preflight seen at 11_100 (after drain grace) still gets its own 1_000ms grace while retirement is >1 grace away.
        assert!(!drain.preflight_overdue_since(11_100., 11_500.));
        assert!(!drain.preflight_overdue_since(11_100., 11_999.));
        // Once drain reaches retire - grace (12_000), every preflight is overdue even if just seen.
        assert!(drain.preflight_overdue_since(11_950., 12_000.));
        // Without retirement cap, only the preflight's own age triggers.
        let mut uncapped = HandoffDrain::default();
        uncapped.set_grace_ms(1_000.);
        uncapped.begin_at(10_000.);
        assert!(!uncapped.preflight_overdue_since(11_100., 12_099.));
        assert!(uncapped.preflight_overdue_since(11_100., 12_100.));
    }
}
#[derive(Default)]
pub struct ConnectionAttachments {
    owned: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>>,
}
impl ConnectionAttachments {
    pub fn attach(&mut self, owner: &str, session: &str) {
        *self
            .owned
            .entry(owner.into())
            .or_default()
            .entry(session.into())
            .or_default() += 1;
    }
    /// The sessions one owner holds, with how many attachments it holds on each.
    pub fn owned_by(&self, owner: &str) -> Vec<(String, usize)> {
        self.owned
            .get(owner)
            .map(|sessions| {
                sessions
                    .iter()
                    .map(|(session, count)| (session.clone(), *count))
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn owns(&self, owner: Option<&str>, session: &str) -> bool {
        owner.is_none_or(|owner| {
            self.owned
                .get(owner)
                .is_some_and(|sessions| sessions.contains_key(session))
        })
    }
    pub fn admit_close(
        &mut self,
        route: (Option<&str>, &str),
        response: &serde_json::Value,
        entry: &mut crate::session_registry::SessionCloseState,
        detach: bool,
        writer: &crate::session_event_writer::SessionWriterActor,
    ) -> Result<Option<(u64, crate::session_teardown::CloseClaim)>, String> {
        let (owner, session) = route;
        if !self.owns(owner, session) {
            return Err("unknown_session".into());
        }
        let claim =
            crate::session_teardown::admit_session_close(writer, session, response, entry, detach)?;
        if claim.is_some()
            && let Some(owner) = owner
        {
            self.release(owner, session);
        }
        Ok(claim)
    }
    /// Removes and returns every attachment one dropped connection still held (senpi
    /// `releaseConnection`'s `sessionsByConnection.delete`).
    pub fn take(&mut self, owner: &str) -> std::collections::BTreeMap<String, usize> {
        self.owned.remove(owner).unwrap_or_default()
    }
    /// Drops every connection's record of a handle the host closed on its own (senpi `forgetSessionOwnership`).
    pub fn forget_session(&mut self, session: &str) {
        self.owned.retain(|_, sessions| {
            sessions.remove(session);
            !sessions.is_empty()
        });
    }
    pub fn take_other_holds(&mut self, session: &str, owner: &str) -> Vec<(String, usize)> {
        let mut taken = Vec::new();
        let connections: Vec<String> = self.owned.keys().cloned().collect();
        for connection in connections {
            if connection == owner {
                continue;
            }
            let holds = self
                .owned
                .get_mut(&connection)
                .and_then(|sessions| sessions.remove(session))
                .unwrap_or(0);
            if self
                .owned
                .get(&connection)
                .is_some_and(std::collections::BTreeMap::is_empty)
            {
                self.owned.remove(&connection);
            }
            if holds > 0 {
                taken.push((connection, holds));
            }
        }
        taken
    }
    pub fn release(&mut self, owner: &str, session: &str) {
        let Some(sessions) = self.owned.get_mut(owner) else {
            return;
        };
        let Some(count) = sessions.get_mut(session) else {
            return;
        };
        if *count == 1 {
            sessions.remove(session);
        } else {
            *count -= 1;
        }
        if sessions.is_empty() {
            self.owned.remove(owner);
        }
    }
}
#[cfg(test)]
mod attachment_tests {
    use super::*;
    #[test]
    fn owned_by_lists_each_session_with_its_attachment_count() {
        let mut attachments = ConnectionAttachments::default();
        attachments.attach("one", "s");
        attachments.attach("one", "s");
        attachments.attach("one", "t");
        assert_eq!(
            attachments.owned_by("one"),
            vec![("s".to_owned(), 2), ("t".to_owned(), 1)]
        );
        assert!(attachments.owned_by("two").is_empty());
    }
    #[test]
    fn public_handle_does_not_authorize_another_connections_close() {
        let mut attachments = ConnectionAttachments::default();
        attachments.attach("one", "s");
        attachments.attach("one", "s");
        assert!(!attachments.owns(Some("two"), "s"));
        assert!(attachments.owns(None, "s"));
        attachments.release("two", "s");
        assert!(attachments.owns(Some("one"), "s"));
        attachments.release("one", "s");
        assert!(attachments.owns(Some("one"), "s"));
        attachments.release("one", "s");
        assert!(!attachments.owns(Some("one"), "s"));
    }
}
#[derive(Default)]
pub struct SharedSessionWidths {
    widths: std::collections::BTreeMap<String, std::collections::BTreeMap<String, f64>>,
}
impl SharedSessionWidths {
    pub fn set_width(&mut self, session: &str, connection: Option<&str>, width: f64) {
        if let Some(connection) = connection {
            self.widths
                .entry(session.into())
                .or_default()
                .insert(connection.into(), width);
        }
    }
    pub fn clear_width(&mut self, session: &str, connection: Option<&str>) {
        if let Some(connection) = connection
            && let Some(widths) = self.widths.get_mut(session)
        {
            widths.remove(connection);
        }
    }
    pub fn clear_connection(&mut self, connection: &str) {
        for widths in self.widths.values_mut() {
            widths.remove(connection);
        }
    }
    pub fn forget_session(&mut self, session: &str) {
        self.widths.remove(session);
    }
    pub fn width(&self, session: &str) -> f64 {
        self.widths
            .get(session)
            .and_then(|widths| widths.values().copied().reduce(f64::min))
            .unwrap_or(80.)
    }
}
#[cfg(test)]
mod width_tests {
    use super::*;
    #[test]
    fn narrowest_live_connection_controls_render_width() {
        let mut widths = SharedSessionWidths::default();
        assert_eq!(widths.width("s"), 80.);
        widths.set_width("s", None, 10.);
        widths.set_width("s", Some("desktop"), 120.);
        widths.set_width("s", Some("phone"), 40.);
        assert_eq!(widths.width("s"), 40.);
        widths.clear_width("s", Some("phone"));
        assert_eq!(widths.width("s"), 120.);
        widths.clear_width("s", Some("desktop"));
        assert_eq!(widths.width("s"), 80.);
    }
}
pub struct SessionIdlePolicy {
    pub idle_eviction_ms: f64,
    pub empty_exit_ms: f64,
    pub memory_pressure: bool,
    empty_since: Option<f64>,
    stopped: bool,
}
impl SessionIdlePolicy {
    pub fn new(idle_eviction_ms: f64, empty_exit_ms: f64) -> Self {
        Self {
            idle_eviction_ms,
            empty_exit_ms,
            memory_pressure: false,
            empty_since: None,
            stopped: false,
        }
    }
    pub async fn run(
        &mut self,
        mut sample: impl FnMut() -> (f64, Vec<IdleSession>, usize, bool),
        mut publish: impl FnMut(IdleSweep, Vec<IdleSession>),
        mut stopped: tokio::sync::watch::Receiver<bool>,
    ) {
        if !self.idle_eviction_ms.is_finite() && !self.empty_exit_ms.is_finite() {
            let _ = stopped.wait_for(|stop| *stop).await;
            return;
        }
        let period = std::time::Duration::from_secs_f64(
            (self.idle_eviction_ms.min(self.empty_exit_ms) / 4.).clamp(20., 5000.) / 1000.,
        );
        let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *stopped.borrow() {
                return;
            }
            tokio::select! {
                changed=stopped.changed()=>{if changed.is_err(){return;}},
                _=timer.tick()=>{
                    let(now,mut sessions,size,can_exit)=sample();
                    let sweep=self.sweep(now,&mut sessions,size,can_exit);let exit=sweep.exit;
                    publish(sweep,sessions);if exit{return;}
                }
            }
        }
    }
    pub fn sweep(
        &mut self,
        now: f64,
        sessions: &mut [IdleSession],
        registry_size: usize,
        can_exit: bool,
    ) -> IdleSweep {
        if self.stopped {
            return IdleSweep {
                evict: vec![],
                exit: false,
            };
        }
        let mut evict = vec![];
        let eviction = if self.memory_pressure {
            self.idle_eviction_ms / 2.
        } else {
            self.idle_eviction_ms
        };
        if eviction.is_finite() {
            for entry in sessions {
                if !entry.open {
                    continue;
                }
                if entry.busy {
                    entry.last_command_at = now;
                    continue;
                }
                if now - entry.last_command_at >= eviction {
                    evict.push(entry.session_id.clone());
                }
            }
        }
        let mut exit = false;
        if self.empty_exit_ms.is_finite() {
            if registry_size == 0 && can_exit {
                if let Some(since) = self.empty_since {
                    if now - since >= self.empty_exit_ms {
                        self.stopped = true;
                        exit = true;
                    }
                } else {
                    self.empty_since = Some(now);
                }
            } else {
                self.empty_since = None;
            }
        }
        IdleSweep { evict, exit }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn busy_work_resets_idle_window_and_pressure_halves_it() {
        let mut policy = SessionIdlePolicy::new(100., 100.);
        let mut sessions = [IdleSession {
            session_id: "s".into(),
            open: true,
            busy: true,
            last_command_at: 0.,
        }];
        assert!(policy.sweep(200., &mut sessions, 1, true).evict.is_empty());
        assert_eq!(sessions[0].last_command_at, 200.);
        sessions[0].busy = false;
        policy.memory_pressure = true;
        assert!(policy.sweep(249., &mut sessions, 1, true).evict.is_empty());
        assert_eq!(policy.sweep(250., &mut sessions, 1, true).evict, vec!["s"]);
    }
    #[test]
    fn connected_client_resets_empty_exit_and_exit_fires_once() {
        let mut policy = SessionIdlePolicy::new(f64::INFINITY, 100.);
        assert!(!policy.sweep(0., &mut [], 0, true).exit);
        assert!(!policy.sweep(100., &mut [], 0, false).exit);
        assert!(!policy.sweep(200., &mut [], 0, true).exit);
        assert!(policy.sweep(300., &mut [], 0, true).exit);
        assert!(!policy.sweep(400., &mut [], 0, true).exit);
    }
}
