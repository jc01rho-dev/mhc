// Source: packages/memory-core/src/sync/account/account-chain.test.ts.
// Source: packages/memory-core/src/sync/account/memory-sync-dod.test.ts.
use super::tests::{options, service};
use super::{account_chain::*, http::*};
use crate::sync::{
    crypto::{
        anchor::{ChainAnchor, creator_anchor},
        rejection::RejectionCounter,
    },
    engine::{error::EngineError, ports::PortFuture},
    recovery::testing::{ACCOUNT, Server, device},
};
use serde_json::json;
use std::rc::Rc;

#[tokio::test]
async fn engine_pauses_with_server_inconsistent_at_a_disagreeing_keyring()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{sealer::create_chain_sealer, verifier::create_chain_verifier};
    use crate::sync::engine::{
        engine::EngineStatus,
        open::{OpenDeviceSyncOptions, SyncSession, open_device_sync},
        ports::{
            AppendRequest, AppendResult, EntryKind, PullPage, PulledEntry, RefusalCode,
            StreamHandlers, Transport, Unsubscribe,
        },
    };

    struct KeyringTransport;
    impl Transport for KeyringTransport {
        fn pull(&self, after: u64, _: usize, _: Option<u64>) -> PortFuture<'_, PullPage> {
            Box::pin(async move {
                let entries = if after < 2 {
                    vec![PulledEntry {
                        seq: 2,
                        kind: EntryKind::Keyring,
                        batch_id: None,
                        digest: String::new(),
                        object_id: String::new(),
                        author: String::new(),
                    }]
                } else {
                    Vec::new()
                };
                Ok(PullPage {
                    snapshot: None,
                    entries,
                    head: 2,
                    more: false,
                })
            })
        }
        fn download<'a>(&'a self, _: &'a str) -> PortFuture<'a, Vec<u8>> {
            Box::pin(async { Err(EngineError::Network) })
        }
        fn reserve<'a>(&'a self, _: usize, _: &'a str) -> PortFuture<'a, String> {
            Box::pin(async { Err(EngineError::Network) })
        }
        fn upload<'a>(&'a self, _: &'a str, _: &'a [u8]) -> PortFuture<'a, ()> {
            Box::pin(async { Err(EngineError::Network) })
        }
        fn append(&self, _: AppendRequest) -> PortFuture<'_, AppendResult> {
            Box::pin(async { Err(EngineError::Network) })
        }
        fn subscribe(&self, _: StreamHandlers) -> Unsubscribe {
            Box::new(|| {})
        }
    }

    let dir = tempfile::tempdir()?;
    let keyring = Rc::new(device(1));
    let server = Server::new(keyring.as_ref(), dir.path());
    let mut rows = server.rows.lock().expect("rows").clone();
    let mut later = rows[0].clone();
    later["seq"] = json!(2);
    later["digest"] = json!("entry-digest");
    rows.push(later);
    let service = service(rows, Some(2));
    let chain = Rc::new(tokio::sync::Mutex::new(
        open_account_chain_with_clock(
            ACCOUNT.into(),
            ChainAnchor::Bootstrap(creator_anchor(ACCOUNT.into(), keyring.as_ref())),
            keyring.clone(),
            create_account_http(options(service)),
            RejectionCounter::default(),
            Some(Rc::new(|| 0)),
        )
        .await?,
    ));
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git"))?;
    let sync = open_device_sync(OpenDeviceSyncOptions {
        on_status_change: None,
        repo_dir: repo,
        state_dir: dir.path().join("state"),
        locks_dir: dir.path().join("locks"),
        session: SyncSession {
            transport: Rc::new(KeyringTransport),
            verifier: Rc::new(create_chain_verifier(
                chain.clone(),
                vec![1; 16],
                RejectionCounter::default(),
            )),
            sealer: Rc::new(create_chain_sealer(
                chain,
                keyring,
                vec![1; 16],
                None,
                Rc::new(|| 0),
            )),
            account: None,
            freeze: None,
        },
        machine_id: Some("fixed".into()),
        log: None,
    })?
    .ok_or("engine lease unavailable")?;
    sync.engine
        .journal()
        .update_state(|state| state.applied = 1)?;

    let report = sync.engine.run_cycle().await?;
    let status = sync.status()?;
    sync.close().await?;

    assert_eq!(report.refused, 1);
    assert_eq!(
        status,
        EngineStatus::Paused {
            seq: 2,
            code: RefusalCode::ServerInconsistent,
        }
    );
    Ok(())
}
