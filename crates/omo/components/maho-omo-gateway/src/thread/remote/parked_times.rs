//! Creation and update times of parked remote sessions (omo `thread/remote/parked-times.ts`; #16767).
//!
//! Listing summaries carry only the last modification. A parked session with an opaque UUID has no embedded
//! creation time, so each device's engine is asked once for its listing: a dormant row naming the durable id,
//! `createdAt` and `updatedAt` fills `created_ms` and `updated_ms` in.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::join_all;
use serde_json::Value;

use crate::thread::remote::ports::{
    RemoteCommandOutcome, RemoteSessionRow, RemoteSessionsPort, RowSource,
};
use crate::thread::remote::remote_ops::reply_data;
use crate::thread::wake::session_target::parse_iso_timestamp_ms;

const LOOKUP_MS: i64 = 2_000;
const READERS: usize = 4;

type Ids = Arc<Mutex<HashMap<String, usize>>>;
type Job = (String, Value, Ids);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fills `created_ms` and `updated_ms` on ended live rows whose 36-character durable id is not UUIDv7, by asking
/// each device's engine endpoints once. A port without `endpoint_keys` returns the rows unchanged.
pub async fn parked_times(
    port: &dyn RemoteSessionsPort,
    rows: Vec<RemoteSessionRow>,
) -> Vec<RemoteSessionRow> {
    let mut wanted: Vec<(String, Ids)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(id) = row.durable_id.as_deref() else {
            continue;
        };
        if row.source == Some(RowSource::Cache)
            || row.state != "ended"
            || id.len() != 36
            || id.as_bytes().get(14) == Some(&b'7')
        {
            continue;
        }
        match wanted.iter().find(|(device, _)| device == &row.device) {
            Some((_, ids)) => {
                lock(ids).insert(id.to_owned(), index);
            }
            None => {
                let ids = Arc::new(Mutex::new(HashMap::from([(id.to_owned(), index)])));
                wanted.push((row.device.clone(), ids));
            }
        }
    }
    if wanted.is_empty() {
        return rows;
    }
    let now = call_budget::now_ms();
    let until = now + call_budget::command_wait_ms(LOOKUP_MS, now);
    let times: Arc<Mutex<HashMap<usize, (i64, i64)>>> = Arc::new(Mutex::new(HashMap::new()));
    let remaining_ms = (until - call_budget::now_ms()).max(0);
    let budget = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(0));
    if tokio::runtime::Handle::try_current().is_ok() {
        let _ = tokio::time::timeout(budget, fetch_times(port, wanted, Arc::clone(&times), until))
            .await;
    } else {
        fetch_times(port, wanted, Arc::clone(&times), until).await;
    }
    let times = lock(&times).clone();
    rows.into_iter()
        .enumerate()
        .map(|(index, mut row)| {
            if let Some((created_ms, updated_ms)) = times.get(&index) {
                row.created_ms = Some(*created_ms);
                row.updated_ms = *updated_ms;
            }
            row
        })
        .collect()
}

async fn fetch_times(
    port: &dyn RemoteSessionsPort,
    wanted: Vec<(String, Ids)>,
    times: Arc<Mutex<HashMap<usize, (i64, i64)>>>,
    until: i64,
) {
    if call_budget::now_ms() >= until {
        return;
    }
    let discovered = join_all(wanted.into_iter().map(|(device, ids)| async move {
        // A device this port cannot name endpoints for is not asked; a port with no `endpoint_keys` asks nothing.
        let endpoints = port.endpoint_keys(device.clone()).await;
        (device, ids, endpoints)
    }))
    .await;
    let mut jobs: Vec<Job> = Vec::new();
    for (device, ids, endpoints) in discovered {
        let Some(endpoints) = endpoints else {
            continue;
        };
        for endpoint in endpoints {
            jobs.push((device.clone(), endpoint, Arc::clone(&ids)));
        }
    }
    if jobs.is_empty() || call_budget::now_ms() >= until {
        return;
    }
    let jobs = Arc::new(Mutex::new(jobs));
    ask(port, jobs, times, until).await;
}

async fn ask(
    port: &dyn RemoteSessionsPort,
    jobs: Arc<Mutex<Vec<Job>>>,
    times: Arc<Mutex<HashMap<usize, (i64, i64)>>>,
    until: i64,
) {
    let workers = (0..READERS).map(|_| {
        let jobs = Arc::clone(&jobs);
        let times = Arc::clone(&times);
        async move {
            loop {
                if call_budget::now_ms() >= until {
                    break;
                }
                let Some((device, endpoint, ids)) = pop(&jobs) else {
                    break;
                };
                if lock(&ids).is_empty() {
                    continue;
                }
                let answer = port
                    .endpoint_command(
                        device,
                        serde_json::json!({
                            "type": "list_sessions",
                            "observe": true,
                            "include_workers": true,
                            "endpoint": endpoint,
                        }),
                    )
                    .await;
                let RemoteCommandOutcome::Ok { response, .. } = answer else {
                    continue;
                };
                let data = reply_data(&response);
                let Some(sessions) = data.get("sessions").and_then(Value::as_array) else {
                    continue;
                };
                for session in sessions {
                    let Some(obj) = session.as_object() else {
                        continue;
                    };
                    if obj.get("dormant").and_then(Value::as_bool) != Some(true) {
                        continue;
                    }
                    let id = obj.get("durableSessionId").and_then(Value::as_str);
                    let created = obj.get("createdAt").and_then(Value::as_str);
                    let updated = obj.get("updatedAt").and_then(Value::as_str);
                    let (Some(id), Some(created), Some(updated)) = (id, created, updated) else {
                        continue;
                    };
                    let Some(index) = lock(&ids).get(id).copied() else {
                        continue;
                    };
                    let (Some(created_ms), Some(updated_ms)) = (
                        parse_iso_timestamp_ms(created),
                        parse_iso_timestamp_ms(updated),
                    ) else {
                        continue;
                    };
                    if !(created_ms >= 0 && created_ms <= updated_ms) {
                        continue;
                    }
                    lock(&ids).remove(id);
                    lock(&times).insert(index, (created_ms, updated_ms));
                }
            }
        }
    });
    join_all(workers).await;
}

fn pop<T>(queue: &Mutex<Vec<T>>) -> Option<T> {
    let mut queue = lock(queue);
    if queue.is_empty() {
        None
    } else {
        Some(queue.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use futures::executor::block_on;
    use serde_json::json;

    use super::*;
    use crate::thread::adapter::BoxFuture;
    use crate::thread::remote::ports::RemoteLocateOutcome;

    const NON_V7_ID: &str = "0bb00001-0000-4000-8000-000000000001";
    const V7_ID: &str = "01932bf3-0280-7abc-8def-0123456789ab";

    struct FakePort {
        keys: Option<Vec<Value>>,
        replies: Vec<RemoteCommandOutcome>,
    }

    impl RemoteSessionsPort for FakePort {
        fn sessions(
            &self,
            _device: Option<String>,
        ) -> BoxFuture<Result<Vec<RemoteSessionRow>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn locate(&self, _device: String, _engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
            Box::pin(async {
                RemoteLocateOutcome::Refused {
                    reason: "unknown_session".to_owned(),
                }
            })
        }

        fn endpoint_keys(&self, _device: String) -> BoxFuture<Option<Vec<Value>>> {
            let keys = self.keys.clone();
            Box::pin(async move { keys })
        }

        fn endpoint_command(
            &self,
            _device: String,
            _rpc: Value,
        ) -> BoxFuture<RemoteCommandOutcome> {
            let reply =
                self.replies
                    .first()
                    .cloned()
                    .unwrap_or_else(|| RemoteCommandOutcome::Refused {
                        reason: "unsupported".to_owned(),
                        detail: None,
                    });
            Box::pin(async move { reply })
        }
    }

    fn parked_row(durable_id: &str, state: &str) -> RemoteSessionRow {
        RemoteSessionRow {
            device: "b".to_owned(),
            session_id: "rk-1".to_owned(),
            durable_id: Some(durable_id.to_owned()),
            state: state.to_owned(),
            updated_ms: 1_700_000_000_000,
            source: Some(RowSource::Live),
            ..RemoteSessionRow::default()
        }
    }

    #[test]
    fn a_port_without_endpoint_keys_returns_the_rows_unchanged() {
        let port = FakePort {
            keys: None,
            replies: Vec::new(),
        };
        let rows = vec![parked_row(NON_V7_ID, "ended")];
        let filled = block_on(parked_times(&port, rows.clone()));
        assert_eq!(filled, rows);
        assert_eq!(filled[0].created_ms, None);
    }

    #[test]
    fn dormant_reply_times_fill_created_and_updated_for_non_v7_ended_rows() {
        let port = FakePort {
            keys: Some(vec![json!({ "type": "list_sessions", "observe": true })]),
            replies: vec![RemoteCommandOutcome::Ok {
                response: json!({
                    "data": {
                        "sessions": [
                            {
                                "dormant": true,
                                "durableSessionId": NON_V7_ID,
                                "createdAt": "2024-11-14T18:32:46.464Z",
                                "updatedAt": "2024-11-15T00:00:00.000Z"
                            },
                            {
                                "dormant": true,
                                "durableSessionId": V7_ID,
                                "createdAt": "2024-01-01T00:00:00.000Z",
                                "updatedAt": "2024-01-02T00:00:00.000Z"
                            }
                        ]
                    }
                }),
                local: false,
                located: None,
            }],
        };
        let rows = vec![parked_row(NON_V7_ID, "ended"), parked_row(V7_ID, "ended")];
        let filled = block_on(parked_times(&port, rows));
        assert_eq!(filled[0].created_ms, Some(1_731_609_166_464));
        assert_eq!(filled[0].updated_ms, 1_731_628_800_000);
        // A UUIDv7 row carries its own creation time and is never asked for.
        assert_eq!(filled[1].created_ms, None);
        assert_eq!(filled[1].updated_ms, 1_700_000_000_000);
    }
}
