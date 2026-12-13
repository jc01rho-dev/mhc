//! `mhc sync disable`: turns memory sync off for this device only; memory on this device stays.
//!
//! The service's switch is cleared first (behind its typed confirmation), then this device is
//! marked off locally, so every later sync session here stays idle. Safe to repeat: a device that
//! is already off answers off again. A refusal never shows the service's own code.
//! Source: packages/omo-native/sync-cli.ts (`disable`) and packages/memory-core/src/sync/account/
//! device-switch.ts.

use memory_core::sync::account::{
    device_switch::{DisableOutcome, disable_sync},
    pairing_http::create_pairing_http,
};

use crate::context::RemoteContext;
use crate::exit::RemoteExit;
use crate::sync_context::SyncContext;
use crate::usage::is_help_flag;

/// What `mhc sync disable` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisableVerbOutcome {
    /// The service's switch and this device's mark are both off.
    Off,
    /// The service would not turn this device's sync off; its code is not shown to the person.
    Refused,
}

const OFF_LINES: [&str; 2] = [
    "Memory sync is off for this device. Memory on this device stays as it is, and your other devices keep syncing.",
    "Run `mhc sync enable` to turn it on again.",
];
const REFUSED_LINE: &str =
    "The service did not turn memory sync off for this device. Run `mhc sync disable` again.";

/// Turns this device's sync off through [`disable_sync`]; the service's answer as the verb states it.
pub async fn disable_in(context: &SyncContext) -> Result<DisableVerbOutcome, String> {
    let pairing = create_pairing_http(context.account_http());
    // The off mark is written under the sign-in this verb started with (#13138).
    context.hold_sign_in().await?;
    match disable_sync(
        &pairing,
        &context.service_device_id,
        &context.pin_dir,
        &context.account,
    )
    .await
    .map_err(|error| format!("mhc sync disable: {error}"))?
    {
        DisableOutcome::Off => Ok(DisableVerbOutcome::Off),
        DisableOutcome::Refused { .. } => Ok(DisableVerbOutcome::Refused),
    }
}

const USAGE: &str = "usage: mhc sync disable\n\n  Turns memory sync off for this device only. Memory on this device stays as it\n  is, and your other devices keep syncing. Run `mhc sync enable` to turn it on\n  again.";

/// Prints one disable answer: the off lines, or the refusal on stderr.
pub fn render(ctx: &RemoteContext, outcome: DisableVerbOutcome) -> i32 {
    match outcome {
        DisableVerbOutcome::Off => {
            for line in OFF_LINES {
                ctx.out(line);
            }
            RemoteExit::Ok.code()
        }
        DisableVerbOutcome::Refused => {
            ctx.err(REFUSED_LINE);
            RemoteExit::Failed.code()
        }
    }
}

/// Answers `--help` and an unknown argument before any sign-in is read; `None` means run.
pub fn disable_args(ctx: &RemoteContext, args: &[String]) -> Option<i32> {
    if args.iter().any(|arg| is_help_flag(arg)) {
        ctx.out(USAGE);
        return Some(RemoteExit::Ok.code());
    }
    let other = args.first()?;
    ctx.err(&format!("mhc sync disable: unknown argument {other}"));
    ctx.err(USAGE);
    Some(RemoteExit::Usage.code())
}

/// Runs `mhc sync disable` over a signed-in context, its arguments already checked by
/// [`disable_args`]; the process exit code.
pub async fn run_disable(ctx: &RemoteContext, context: &SyncContext) -> i32 {
    match disable_in(context).await {
        Ok(outcome) => render(ctx, outcome),
        Err(error) => {
            ctx.err(&error);
            RemoteExit::Failed.code()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use memory_core::sync::{
        account::device_keyring::device_keyring_from_material,
        engine::{
            adapters::http_transport::{
                HttpClient, HttpRequest, HttpResponse, HttpTransportOptions, StreamResponse,
            },
            error::EngineError,
            ports::PortFuture,
        },
        keyring_port::{DeviceKeyMaterial, generate_device_key_material},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::sync_context::SyncContext;

    const ACCOUNT: &str = "acct";

    /// The account service's switch routes: `POST /v1/confirm` answers a ready token unless the
    /// service refuses, and `PUT /v1/devices/<id>/sync` turns the device off for that token.
    struct Service {
        refuse: bool,
        seen: RefCell<Vec<(String, String, Value)>>,
    }

    impl HttpClient for Service {
        fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
            Box::pin(async move {
                let path = request.url.replace("https://test.invalid", "");
                let body: Value = match request.body.as_deref() {
                    Some(raw) => serde_json::from_slice(raw)
                        .map_err(|error| EngineError::Other(error.to_string()))?,
                    None => Value::Null,
                };
                self.seen
                    .borrow_mut()
                    .push((request.method.to_string(), path.clone(), body));
                if self.refuse {
                    return Ok(HttpResponse {
                        status: 403,
                        body: br#"{"error":{"code":"not_found"}}"#.to_vec(),
                    });
                }
                if path == "/v1/confirm" {
                    return Ok(HttpResponse {
                        status: 200,
                        body: json!({"ready":true,"token":"tok"}).to_string().into_bytes(),
                    });
                }
                Ok(HttpResponse {
                    status: 204,
                    body: Vec::new(),
                })
            })
        }

        fn open_stream(&self, _request: HttpRequest) -> PortFuture<'_, StreamResponse> {
            Box::pin(async { Err(EngineError::Network) })
        }
    }

    /// A signed-in context over the fake service, with a real device keyring and a temp pin dir.
    fn context(service: Rc<Service>, pin_dir: &std::path::Path) -> SyncContext {
        let generated = generate_device_key_material().expect("keys");
        let keyring = device_keyring_from_material(&DeviceKeyMaterial {
            signing_private_pkcs8: generated.material.signing_private_pkcs8,
            sealing_private_pkcs8: generated.material.sealing_private_pkcs8,
        })
        .expect("keyring");
        SyncContext {
            account: ACCOUNT.into(),
            service_device_id: "svc-1".into(),
            service_origin: "https://test.invalid".into(),
            keyring: Rc::new(keyring),
            pin_dir: pin_dir.to_path_buf(),
            fence: None,
            http: HttpTransportOptions {
                base_url: "https://test.invalid".into(),
                token: Rc::new(|| Box::pin(async { Ok("token".into()) })),
                client: service,
            },
        }
    }

    #[tokio::test]
    async fn turning_sync_off_spends_the_confirmation_and_marks_this_device() {
        // Given a service that enforces its typed confirmation.
        let dir = tempfile::tempdir().expect("state");
        let service = Rc::new(Service {
            refuse: false,
            seen: RefCell::new(Vec::new()),
        });
        let context = context(Rc::clone(&service), dir.path());
        // When the verb turns this device's sync off.
        let outcome = disable_in(&context).await.expect("disable");
        // Then only this device's switch was turned off, with the token the confirmation issued,
        // and this device is marked off locally.
        assert_eq!(outcome, DisableVerbOutcome::Off);
        assert_eq!(
            *service.seen.borrow(),
            vec![
                (
                    "POST".to_owned(),
                    "/v1/confirm".to_owned(),
                    json!({"action":"sync.disable_device","target":"svc-1"})
                ),
                (
                    "PUT".to_owned(),
                    "/v1/devices/svc-1/sync".to_owned(),
                    json!({"enabled":false,"confirmToken":"tok"})
                ),
            ]
        );
        assert!(
            memory_core::sync::account::device_switch::is_device_sync_off(dir.path(), ACCOUNT)
                .expect("off mark")
        );
    }

    #[tokio::test]
    async fn a_service_refusal_leaves_this_device_on_and_says_so_without_its_code() {
        // Given a service that refuses the switch.
        let dir = tempfile::tempdir().expect("state");
        let service = Rc::new(Service {
            refuse: true,
            seen: RefCell::new(Vec::new()),
        });
        let context = context(Rc::clone(&service), dir.path());
        // When the verb runs.
        let outcome = disable_in(&context).await.expect("disable");
        // Then the refusal is the answer, this device is still on, and the service's code is not shown.
        assert_eq!(outcome, DisableVerbOutcome::Refused);
        assert!(
            !memory_core::sync::account::device_switch::is_device_sync_off(dir.path(), ACCOUNT)
                .expect("off mark")
        );
    }

    #[test]
    fn turning_sync_off_says_memory_stays_and_how_to_turn_it_back_on() {
        let (ctx, out, err) = test_context();
        assert_eq!(render(&ctx, DisableVerbOutcome::Off), 0);
        assert_eq!(render(&ctx, DisableVerbOutcome::Refused), 1);
        let out = std::mem::take(&mut *out.lock().expect("out"));
        let err = std::mem::take(&mut *err.lock().expect("err"));
        assert_eq!(out, OFF_LINES);
        assert_eq!(err, vec![REFUSED_LINE]);
    }

    /// A `RemoteContext` whose sinks record into the returned lines.
    type Lines = Arc<std::sync::Mutex<Vec<String>>>;

    fn test_context() -> (RemoteContext, Lines, Lines) {
        let out = Arc::new(std::sync::Mutex::new(Vec::new()));
        let err = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (out_sink, err_sink) = (Arc::clone(&out), Arc::clone(&err));
        let ctx = RemoteContext {
            state_dir: std::path::PathBuf::new(),
            agent_dir: std::path::PathBuf::new(),
            version: "0.0.0-test".into(),
            mhc_bin: None,
            output: Arc::new(move |line: &str| {
                out_sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line.to_owned());
            }),
            error: Arc::new(move |line: &str| {
                err_sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line.to_owned());
            }),
            now: Arc::new(|| 0),
            cold_wake: None,
            request_timeout: std::time::Duration::from_secs(20),
        };
        (ctx, out, err)
    }
}
