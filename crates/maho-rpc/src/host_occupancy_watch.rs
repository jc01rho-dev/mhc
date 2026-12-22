//! A socket host's answer to `watch_host_occupancy` (senpi `host-occupancy-watch.ts`, oh-my-openagent#14272): how
//! many of its attached connections still occupy it, sent to every watcher at once and again whenever the number
//! changes. A connection occupies the host while it holds a session, has an open or a command in flight, or has
//! never held a session at all (an ensure's attach hold, a client that has not opened yet). One whose sessions have
//! all closed stops counting, so a parent that keeps its shard connection after its last session does not keep a
//! 0-session host alive.
//!
//! A watcher is the supervisor's observer link; while one is connected the host's own empty exit stays with the
//! supervisor ([`HostOccupancyWatch::watching`]).
use crate::host_observe_request::{
    HOST_OCCUPANCY_RECORD, is_observing_request, observing_hold_change,
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Default)]
pub struct HostOccupancyWatch {
    watchers: BTreeSet<String>,
    in_flight: HashMap<String, usize>,
    /// Connections that held a session here at least once: only these stop counting once they hold nothing.
    held_once: HashSet<String>,
    /// A viewer's explicit `hold_host` lease (oh-my-openagent#8645): counts as occupancy until released or the
    /// connection leaves, even after the session it opened has closed and its later reads only observe.
    leases: HashSet<String>,
    reported: Option<usize>,
}

impl HostOccupancyWatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn watching(&self) -> bool {
        !self.watchers.is_empty()
    }

    pub fn watch<'a>(
        &mut self,
        connection: &str,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
        mut send: impl FnMut(&str, Value),
    ) {
        self.watchers.insert(connection.to_owned());
        let holders = self.holders(connections, attached, holds_sessions);
        self.reported = Some(holders);
        send(
            connection,
            json!({"type": HOST_OCCUPANCY_RECORD, "holders": holders}),
        );
    }

    /// A line from `connection` started. A marked observing read holds the host only through its `hold_host` lease:
    /// it never enters `in_flight` and the caller has nothing to end (`false`). Any other line holds the host until
    /// the caller ends it (`true`). The lease is remembered even before the connection's first open, so closing its
    /// session cannot release a remote viewer's hold (#8645).
    pub fn begin<'a>(
        &mut self,
        connection: &str,
        line: &str,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
        send: impl FnMut(&str, Value),
    ) -> bool {
        if line.contains("observe") && is_observing_request(line) {
            // ClientOccupancy stops tracking the observer on attachment. Remember even a lease taken before the
            // first open, so closing that session cannot release the viewer's hold.
            let hold = observing_hold_change(line);
            match hold {
                Some(true) => {
                    self.leases.insert(connection.to_owned());
                }
                Some(false) => {
                    self.leases.remove(connection);
                }
                None => {}
            }
            if hold.is_some() {
                self.refresh(connections, attached, holds_sessions, send);
            }
            return false;
        }
        *self.in_flight.entry(connection.to_owned()).or_insert(0) += 1;
        self.refresh(connections, attached, holds_sessions, send);
        true
    }

    pub fn end<'a>(
        &mut self,
        connection: &str,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
        send: impl FnMut(&str, Value),
    ) {
        if holds_sessions(connection) {
            self.held_once.insert(connection.to_owned());
        }
        if let Some(count) = self.in_flight.get_mut(connection) {
            if *count > 1 {
                *count -= 1;
            } else {
                self.in_flight.remove(connection);
            }
        }
        self.refresh(connections, attached, holds_sessions, send);
    }

    pub fn forget<'a>(
        &mut self,
        connection: &str,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
        send: impl FnMut(&str, Value),
    ) {
        self.watchers.remove(connection);
        self.in_flight.remove(connection);
        self.held_once.remove(connection);
        self.leases.remove(connection);
        self.refresh(connections, attached, holds_sessions, send);
    }

    pub fn refresh<'a>(
        &mut self,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
        mut send: impl FnMut(&str, Value),
    ) {
        if self.watchers.is_empty() {
            return;
        }
        let holders = self.holders(connections, attached, holds_sessions);
        if self.reported == Some(holders) {
            return;
        }
        self.reported = Some(holders);
        let record = json!({"type": HOST_OCCUPANCY_RECORD, "holders": holders});
        for watcher in &self.watchers {
            send(watcher, record.clone());
        }
    }

    fn holders<'a>(
        &mut self,
        connections: impl IntoIterator<Item = &'a str>,
        attached: impl Fn(&str) -> bool,
        holds_sessions: impl Fn(&str) -> bool,
    ) -> usize {
        let mut holders = 0;
        for connection in connections {
            if self.watchers.contains(connection) || !attached(connection) {
                continue;
            }
            let holding = holds_sessions(connection);
            if holding {
                self.held_once.insert(connection.to_owned());
            }
            if holding
                || self.leases.contains(connection)
                || self.in_flight.contains_key(connection)
                || !self.held_once.contains(connection)
            {
                holders += 1;
            }
        }
        holders
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_whose_sessions_closed_stops_counting_while_fresh_and_in_flight_ones_count() {
        let mut watch = HostOccupancyWatch::new();
        let conns = ["obs", "parent", "fresh"];
        let mut parent_holds = false;
        let mut sent = Vec::<(String, usize)>::new();

        watch.watch(
            "obs",
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert!(watch.watching());
        assert_eq!(sent, [("obs".into(), 2)]);

        parent_holds = true;
        let command = "{\"type\":\"prompt\"}";
        assert!(watch.begin(
            "parent",
            command,
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        watch.end(
            "parent",
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.len(), 1);

        parent_holds = false;
        watch.refresh(
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent, [("obs".into(), 2), ("obs".into(), 1)]);

        watch.begin(
            "parent",
            command,
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 2)));
        watch.end(
            "parent",
            conns,
            |c| c != "obs",
            |c| c == "parent" && parent_holds,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 1)));

        watch.forget(
            "obs",
            conns,
            |c| c != "obs",
            |_| false,
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert!(!watch.watching());
    }

    // oh-my-openagent#8645: after the last close, marked observing reads on that socket no longer hold it open and
    // do not enter the in-flight count, so the idle window is never restarted by a poll.
    #[test]
    fn a_marked_observing_read_after_the_last_close_holds_nothing() {
        let mut watch = HostOccupancyWatch::new();
        let conns = ["obs", "worker"];
        let holds = std::cell::Cell::new(false);
        let mut sent = Vec::<(String, usize)>::new();
        watch.watch(
            "obs",
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        // Never held a session: still counts until its first open.
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 1)));
        assert!(watch.begin(
            "worker",
            r#"{"type":"open_session","cwd":"/w"}"#,
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        holds.set(true);
        watch.end(
            "worker",
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 1)));
        // The session closed: with nothing held, this connection stops counting.
        holds.set(false);
        watch.refresh(
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 0)));
        let poll = r#"{"type":"list_sessions","observe":true}"#;
        assert!(!watch.begin(
            "worker",
            poll,
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        watch.refresh(
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 0)));
    }

    // oh-my-openagent#8645: a viewer's explicit lease taken before its worker opened, or after it closed, is not
    // released by the close and keeps the host open until `hold_host: false` or the connection leaving.
    #[test]
    fn a_viewer_hold_host_lease_survives_its_worker_closing_and_ends_on_release() {
        let mut watch = HostOccupancyWatch::new();
        let conns = ["obs", "viewer"];
        let holds = std::cell::Cell::new(false);
        let mut sent = Vec::<(String, usize)>::new();
        watch.watch(
            "obs",
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        let lease = r#"{"type":"get_protocol_info","observe":true,"hold_host":true}"#;
        assert!(!watch.begin(
            "viewer",
            lease,
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 1)));
        holds.set(true);
        watch.end(
            "viewer",
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        // The worker closed and the same socket only observes: the lease still holds it.
        holds.set(false);
        watch.refresh(
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 1)));
        let release = r#"{"type":"get_protocol_info","observe":true,"hold_host":false}"#;
        assert!(!watch.begin(
            "viewer",
            release,
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 0)));
        // A lease dies with the connection that took it: once it is gone it no longer counts.
        assert!(!watch.begin(
            "viewer",
            lease,
            conns,
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        ));
        watch.forget(
            "viewer",
            ["obs"],
            |c| c != "obs",
            |_| holds.get(),
            |to, rec| sent.push((to.to_owned(), rec["holders"].as_u64().unwrap() as usize)),
        );
        assert_eq!(sent.last(), Some(&("obs".to_owned(), 0)));
    }
}
