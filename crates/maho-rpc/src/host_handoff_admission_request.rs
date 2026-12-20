//! The handoff admission as the REQUESTER asks for it (senpi `host-handoff-admission-request.ts`, senpi#7044):
//! `admit_handoff` before anything is spawned, over a connection it keeps open, and `drain_for_handoff` over that
//! same connection once its successor owns the socket. The connection is what binds the grant
//! (`host_handoff_admission`): closing it gives the grant up, and the drain it carries reaches the host that admitted,
//! whoever serves the public path by then.
use maho_core::engine_build_identity::EngineBuildIdentity;
use serde_json::{Value, json};

const ADMISSION_REQUEST_ID: &str = "handoff-admission";
#[cfg(unix)]
const DRAIN_REQUEST_ID: &str = "handoff-drain";

/// What the host that admitted made of its grant shown back. `Gone`: its connection ended with no answer, so it is
/// leaving already (it noticed on its own that it lost the public socket). `Unconfirmed`: it refused, or did not
/// answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmittedDrainOutcome {
    Draining,
    Gone,
    Unconfirmed,
}

/// A grant the running host issued, held on the connection it was issued on.
pub struct HeldAdmission {
    admission_id: String,
    #[cfg(unix)]
    reader: Option<tokio::io::BufReader<tokio::net::UnixStream>>,
}

impl HeldAdmission {
    /// Shows the grant back to the host that admitted it; `Unconfirmed` when it does not confirm within the bound.
    pub async fn drain(&mut self, drain_timeout_ms: u64) -> AdmittedDrainOutcome {
        #[cfg(unix)]
        {
            let Some(reader) = self.reader.as_mut() else {
                return AdmittedDrainOutcome::Gone;
            };
            let request = json!({
                "id": DRAIN_REQUEST_ID,
                "type": crate::host_handoff_admission::DRAIN_FOR_HANDOFF_COMMAND,
                "admission_id": self.admission_id.as_str(),
            });
            match ask_kept(reader, &request, drain_timeout_ms).await {
                Ok(Some(data)) if data["draining"] == true => AdmittedDrainOutcome::Draining,
                Ok(_) => AdmittedDrainOutcome::Unconfirmed,
                Err(()) => AdmittedDrainOutcome::Gone,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (drain_timeout_ms, &self.admission_id);
            AdmittedDrainOutcome::Unconfirmed
        }
    }

    /// Ends the connection, and with it a grant that was not used.
    pub fn close(&mut self) {
        #[cfg(unix)]
        {
            self.reader = None;
        }
    }
}

/// `successor_engine`: the engine the successor binary reported, absent when it reported none (the host then refuses
/// unless the downgrade is allowed). `downgrade_consent`: the nonce of the operator's consent this requester recorded
/// in the running generation's directory; only with it does the request say `allow_downgrade`.
pub struct HandoffAdmissionTerms<'a> {
    pub successor_engine: Option<&'a EngineBuildIdentity>,
    pub downgrade_consent: Option<&'a str>,
}

pub enum HandoffAdmissionOutcome {
    Admitted {
        admission: HeldAdmission,
    },
    Refused {
        refused: &'static str,
        detail: String,
    },
}

pub async fn request_handoff_admission(
    socket: &str,
    terms: HandoffAdmissionTerms<'_>,
    timeout_ms: u64,
) -> HandoffAdmissionOutcome {
    let mut command = json!({"id": ADMISSION_REQUEST_ID, "type": crate::host_handoff_admission::ADMIT_HANDOFF_COMMAND});
    if let Some(engine) = terms.successor_engine {
        command["successor_engine"] =
            json!({"text": engine.text.as_str(), "ordinal": engine.ordinal});
    }
    if let Some(downgrade_consent) = terms.downgrade_consent {
        command["allow_downgrade"] = Value::Bool(true);
        command["downgrade_consent"] = Value::String(downgrade_consent.to_owned());
    }
    #[cfg(unix)]
    {
        let Ok((mut connection, _info)) =
            crate::host_probe::authenticated_host_socket(socket, &command, timeout_ms, None).await
        else {
            return refusal_outcome(None);
        };
        let Ok(frame) = connection.request(command.clone()).await else {
            return refusal_outcome(None);
        };
        let data = frame.get("data").cloned().unwrap_or(Value::Null);
        if frame["success"] == true
            && data.get("admitted").and_then(Value::as_bool) == Some(true)
            && let Some(admission_id) = data.get("admission_id").and_then(Value::as_str)
        {
            match connection.into_stream() {
                Ok(stream) => {
                    return HandoffAdmissionOutcome::Admitted {
                        admission: HeldAdmission {
                            admission_id: admission_id.to_owned(),
                            reader: Some(tokio::io::BufReader::new(stream)),
                        },
                    };
                }
                Err(_) => return refusal_outcome(None),
            }
        }
        refusal_outcome(Some(&data))
    }
    #[cfg(not(unix))]
    {
        let data = crate::host_probe::request_on_socket(socket, &command, timeout_ms).await;
        if let Some(admission_id) = data
            .as_ref()
            .filter(|data| data.get("admitted").and_then(Value::as_bool) == Some(true))
            .and_then(|data| data.get("admission_id"))
            .and_then(Value::as_str)
        {
            return HandoffAdmissionOutcome::Admitted {
                admission: HeldAdmission {
                    admission_id: admission_id.to_owned(),
                },
            };
        }
        refusal_outcome(data.as_ref())
    }
}

/// The refusal an answer reads as: `older_engine` when the host named a refused successor engine, anything else as
/// `not_admitted`.
fn refusal_outcome(data: Option<&Value>) -> HandoffAdmissionOutcome {
    let detail = data
        .and_then(|data| data.get("detail"))
        .and_then(Value::as_str);
    if data
        .and_then(|data| data.get("refused"))
        .and_then(Value::as_str)
        == Some("older_engine")
        && let Some(detail) = detail
    {
        return HandoffAdmissionOutcome::Refused {
            refused: "older_engine",
            detail: detail.to_owned(),
        };
    }
    HandoffAdmissionOutcome::Refused {
        refused: "not_admitted",
        detail: detail.map_or_else(
            || "the running host gave no usable answer to admit_handoff".to_owned(),
            str::to_owned,
        ),
    }
}

/// One more request over a kept connection: its answer `data`, `Ok(None)` when no answer with that id arrived in
/// time, or `Err(())` when the connection is gone. The answer comes from the process first asked, whoever serves the
/// path now.
#[cfg(unix)]
async fn ask_kept(
    reader: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    request: &Value,
    timeout_ms: u64,
) -> Result<Option<Value>, ()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let id = request["id"].clone();
    let asked = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
        if reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .is_err()
        {
            return Err(());
        }
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => return Err(()),
                Ok(_) => {}
            }
            let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if frame["id"] != id {
                continue;
            }
            if frame["success"] == true {
                return Ok(Some(frame.get("data").cloned().unwrap_or(Value::Null)));
            }
            return Ok(None);
        }
    })
    .await;
    match asked {
        Ok(result) => result,
        Err(_elapsed) => Ok(None),
    }
}
