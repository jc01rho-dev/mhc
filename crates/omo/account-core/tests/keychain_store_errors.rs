use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_core::keychain_helper::access::HelperAccess;
use account_core::keychain_helper::approval_cache::create_approval_cache;
use account_core::keychain_helper::client::{HelperError, HelperLease, HelperReply, HelperVerb};
use account_core::keychain_helper::darwin_read::{DarwinReadDeps, HelperReadError, ReadFailure};
use account_core::keychain_helper::darwin_store::{
    DarwinSection, DarwinStoreDeps, HelperDeleteRefused, WriteError, WriteIntent,
};

struct Lease;

impl HelperLease for Lease {
    fn hand_over(&self, _pid: u32) -> Result<(), String> {
        Ok(())
    }

    fn restore(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn clear_preserves_the_error_when_own_identity_deletion_fails() {
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: "account".to_string(),
            access: HelperAccess::Ready {
                path: PathBuf::from("helper"),
                call: Arc::new(|_, _| {
                    Ok(HelperReply {
                        error: Some(HelperError::NotOwned),
                        ..HelperReply::default()
                    })
                }),
            },
            own_silent_get: Box::new(|| Ok(None)),
            cache: create_approval_cache(),
            take_prompt_lock: Box::new(|| None),
            hand_off: None,
            no_dialog: true,
            background: false,
            row8b: None,
        },
        own_overwrite: Box::new(|_| Ok(())),
        own_delete: Box::new(|_| Err(HelperReadError::new(ReadFailure::Locked, "keychain locked"))),
        notice: Box::new(|_| {}),
    };

    let result = DarwinSection::new(&deps, &Lease).clear();

    assert!(matches!(
        result,
        Err(WriteError::Read(HelperReadError {
            failure: ReadFailure::Locked,
            ..
        }))
    ));
}

#[test]
fn a_silent_read_with_no_value_still_retires_the_unreadable_item() {
    // Upstream's row 8b counts the item read only when its own identity answers a value; a silent read
    // that answers nothing leaves `lastRead` empty, so the fresh sign-in still moves the old item aside.
    let retires = Arc::new(AtomicUsize::new(0));
    let calls = retires.clone();
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: "account".to_string(),
            access: HelperAccess::Ready {
                path: PathBuf::from("helper"),
                call: Arc::new(move |request, _| {
                    if request.verb == HelperVerb::Retire {
                        calls.fetch_add(1, Ordering::SeqCst);
                        return Ok(HelperReply {
                            ok: Some(true),
                            slot: Some(0),
                            ..HelperReply::default()
                        });
                    }
                    Ok(HelperReply {
                        owned: Some(false),
                        ok: if request.verb == HelperVerb::Write {
                            Some(true)
                        } else {
                            None
                        },
                        ..HelperReply::default()
                    })
                }),
            },
            own_silent_get: Box::new(|| Ok(None)),
            cache: create_approval_cache(),
            take_prompt_lock: Box::new(|| None),
            hand_off: None,
            no_dialog: true,
            background: false,
            row8b: None,
        },
        own_overwrite: Box::new(|_| Ok(())),
        own_delete: Box::new(|_| Ok(false)),
        notice: Box::new(|_| {}),
    };

    let result = DarwinSection::new(&deps, &Lease).write("new", WriteIntent::FreshSignIn, None);

    assert!(
        result.is_ok(),
        "a fresh sign-in over an unreadable item succeeds"
    );
    assert_eq!(retires.load(Ordering::SeqCst), 1);
}

#[test]
fn fresh_sign_in_does_not_retire_an_item_when_silent_read_is_unavailable() {
    let retires = Arc::new(AtomicUsize::new(0));
    let calls = retires.clone();
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: "account".to_string(),
            access: HelperAccess::Ready {
                path: PathBuf::from("helper"),
                call: Arc::new(move |request, _| {
                    if request.verb == HelperVerb::Retire {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(HelperReply {
                        owned: Some(false),
                        ..HelperReply::default()
                    })
                }),
            },
            own_silent_get: Box::new(|| {
                Err(HelperReadError::new(
                    ReadFailure::InteractionUnavailable,
                    "silent read unavailable",
                ))
            }),
            cache: create_approval_cache(),
            take_prompt_lock: Box::new(|| None),
            hand_off: None,
            no_dialog: true,
            background: false,
            row8b: None,
        },
        own_overwrite: Box::new(|_| Ok(())),
        own_delete: Box::new(|_| Ok(false)),
        notice: Box::new(|_| {}),
    };

    let result = DarwinSection::new(&deps, &Lease).write("new", WriteIntent::FreshSignIn, None);

    assert!(matches!(
        result,
        Err(WriteError::Read(HelperReadError {
            failure: ReadFailure::InteractionUnavailable,
            ..
        }))
    ));
    assert_eq!(retires.load(Ordering::SeqCst), 0);
}

#[test]
fn an_unlocked_store_refusing_the_delete_fails_as_delete_refused_with_the_osstatus() {
    let own_delete_calls = Arc::new(AtomicUsize::new(0));
    let calls = own_delete_calls.clone();
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: "account".to_string(),
            access: HelperAccess::Ready {
                path: PathBuf::from("helper"),
                call: Arc::new(|request, _| {
                    if request.verb == HelperVerb::Remove {
                        return Ok(HelperReply {
                            error: Some(HelperError::Store),
                            status: Some(-25293.0),
                            ..HelperReply::default()
                        });
                    }
                    Ok(HelperReply::default())
                }),
            },
            own_silent_get: Box::new(|| Ok(None)),
            cache: create_approval_cache(),
            take_prompt_lock: Box::new(|| None),
            hand_off: None,
            no_dialog: true,
            background: false,
            row8b: None,
        },
        own_overwrite: Box::new(|_| Ok(())),
        own_delete: Box::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }),
        notice: Box::new(|_| {}),
    };

    let result = DarwinSection::new(&deps, &Lease).clear();

    match result {
        Err(WriteError::DeleteRefused(refused)) => {
            assert_eq!(refused.status, Some(-25293.0));
            assert!(refused.to_string().contains("-25293"));
        }
        other => panic!("expected DeleteRefused, got {other:?}"),
    }
    assert_eq!(
        own_delete_calls.load(Ordering::SeqCst),
        0,
        "own identity delete is not tried for a helper refusal"
    );
}

#[test]
fn a_locked_keychain_delete_refusal_stays_the_locked_outcome() {
    let deps = DarwinStoreDeps {
        read: DarwinReadDeps {
            account: "account".to_string(),
            access: HelperAccess::Ready {
                path: PathBuf::from("helper"),
                call: Arc::new(|request, _| {
                    if request.verb == HelperVerb::Remove {
                        return Ok(HelperReply {
                            error: Some(HelperError::Locked),
                            status: Some(-25308.0),
                            ..HelperReply::default()
                        });
                    }
                    Ok(HelperReply::default())
                }),
            },
            own_silent_get: Box::new(|| Ok(None)),
            cache: create_approval_cache(),
            take_prompt_lock: Box::new(|| None),
            hand_off: None,
            no_dialog: true,
            background: false,
            row8b: None,
        },
        own_overwrite: Box::new(|_| Ok(())),
        own_delete: Box::new(|_| Ok(false)),
        notice: Box::new(|_| {}),
    };

    let result = DarwinSection::new(&deps, &Lease).clear();

    assert!(matches!(
        result,
        Err(WriteError::Read(HelperReadError {
            failure: ReadFailure::Locked,
            ..
        }))
    ));
}
