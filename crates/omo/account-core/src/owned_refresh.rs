//! omo `packages/account-core/src/owned-refresh.ts`: journaled, owned credential rotation.

use std::future::Future;

use crate::protocol::{ApiRefusal, Credentials, RefusalCode};
use crate::protocol_v2::owned_credential;
use crate::recovery_clock::RecoveryClockReading;
use crate::refresh_attempt::{
    RefreshAttempt, RefreshAttemptState, eligible_attempt, new_idempotency_key, new_refresh_attempt,
};

pub struct OwnedRefreshOptions<'a, Clock, Write, Rotate> {
    pub origin: &'a str,
    pub current: &'a Credentials,
    pub clock: Clock,
    pub write: Write,
    pub rotate: Rotate,
}

pub enum RotationError<E> {
    Storage(E),
    Refused(Box<ApiRefusal>),
    Transport,
}

pub enum OwnedRefreshError<E> {
    Storage(E),
    Entropy(getrandom::Error),
    Journal(serde_json::Error),
    InvalidCredential,
    RecoveryExhausted,
    RecoveryPending {
        deadline: i64,
    },
    SessionEnded {
        code: RefusalCode,
        device_revoked: bool,
    },
    /// A definitive service refusal (e.g. 403 `terms_not_accepted`) that consumes no
    /// token: the pre-send record was restored and the typed refusal is rethrown.
    DefinitiveRefusal(Box<ApiRefusal>),
}

impl<E> std::fmt::Debug for OwnedRefreshError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(_) => f.write_str("Storage"),
            Self::Entropy(error) => f.debug_tuple("Entropy").field(error).finish(),
            Self::Journal(error) => f.debug_tuple("Journal").field(error).finish(),
            Self::InvalidCredential => f.write_str("InvalidCredential"),
            Self::RecoveryExhausted => f.write_str("RecoveryExhausted"),
            Self::RecoveryPending { deadline } => f
                .debug_struct("RecoveryPending")
                .field("deadline", deadline)
                .finish(),
            Self::SessionEnded {
                code,
                device_revoked,
            } => f
                .debug_struct("SessionEnded")
                .field("code", code)
                .field("device_revoked", device_revoked)
                .finish(),
            Self::DefinitiveRefusal(error) => f
                .debug_struct("DefinitiveRefusal")
                .field("code", &error.code)
                .field("status", &error.status)
                .finish(),
        }
    }
}

impl<E> std::fmt::Display for OwnedRefreshError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(_) => f.write_str("Credential storage failed."),
            Self::Entropy(_) => f.write_str("Could not generate a refresh attempt key."),
            Self::Journal(_) => f.write_str("Could not encode the refresh attempt."),
            Self::InvalidCredential => f.write_str("The owned credential is invalid."),
            Self::RecoveryExhausted => {
                f.write_str("Refresh recovery can no longer be proved safe. Sign in again.")
            }
            Self::RecoveryPending { .. } => {
                f.write_str("The refresh outcome is unknown. Retry before the recovery deadline.")
            }
            Self::SessionEnded { .. } => f.write_str("The session ended. Sign in again."),
            Self::DefinitiveRefusal(error) => f.write_str(error.message.as_str()),
        }
    }
}

impl<E> std::error::Error for OwnedRefreshError<E> {}

fn journal(
    current: &Credentials,
    attempt: &RefreshAttempt,
) -> Result<Credentials, serde_json::Error> {
    let mut next = current.clone();
    next.refresh_state = Some("uncertain".to_owned());
    next.refresh_attempt = Some(serde_json::to_value(attempt)?);
    Ok(next)
}

fn terminal(code: &str) -> bool {
    matches!(
        code,
        "unauthorized"
            | "invalid_grant"
            | "account_deleted"
            | "reauth_required"
            | "device_revoked"
            | "client_upgrade_required"
            | "writer_floor_mismatch"
            | "refresh_recovery_expired"
    )
}

fn revoked(code: &str) -> bool {
    matches!(
        code,
        "account_deleted" | "reauth_required" | "device_revoked"
    )
}

pub async fn refresh_owned_credential<
    Clock,
    ClockFuture,
    Write,
    WriteFuture,
    Rotate,
    RotateFuture,
    E,
>(
    mut options: OwnedRefreshOptions<'_, Clock, Write, Rotate>,
) -> Result<Credentials, OwnedRefreshError<E>>
where
    Clock: FnMut() -> ClockFuture,
    ClockFuture: Future<Output = Option<RecoveryClockReading>>,
    Write: FnMut(Credentials) -> WriteFuture,
    WriteFuture: Future<Output = Result<(), E>>,
    Rotate: FnMut(Credentials, RefreshAttempt) -> RotateFuture,
    RotateFuture: Future<Output = Result<Credentials, RotationError<E>>>,
{
    let current =
        owned_credential(options.current).map_err(|_| OwnedRefreshError::InvalidCredential)?;
    let owner = current
        .grant
        .owner
        .as_ref()
        .ok_or(OwnedRefreshError::InvalidCredential)?;
    let token = &current.grant.token.refresh_token;
    let first = (options.clock)()
        .await
        .ok_or(OwnedRefreshError::RecoveryExhausted)?;

    if current.refresh_state.as_deref() == Some("uncertain") && current.refresh_attempt.is_none() {
        return Err(OwnedRefreshError::RecoveryExhausted);
    }
    let expires =
        chrono::DateTime::parse_from_rfc3339(&current.grant.token.access_token_expires_at)
            .map_err(|_| OwnedRefreshError::InvalidCredential)?
            .timestamp_millis();
    if current.refresh_attempt.is_none() && expires > first.wall_time_ms.saturating_add(30_000) {
        return Ok(current);
    }

    let attempt = match &current.refresh_attempt {
        Some(raw) => eligible_attempt(raw, options.origin, owner, token, Some(&first))
            .ok_or(OwnedRefreshError::RecoveryExhausted)?,
        None => {
            let key = new_idempotency_key().map_err(OwnedRefreshError::Entropy)?;
            let attempt = new_refresh_attempt(options.origin, owner, token, &first, key);
            (options.write)(journal(&current, &attempt).map_err(OwnedRefreshError::Journal)?)
                .await
                .map_err(OwnedRefreshError::Storage)?;
            attempt
        }
    };
    let mut sent = attempt.clone();
    sent.state = RefreshAttemptState::SentUnknown;
    let sent_record = journal(&current, &sent).map_err(OwnedRefreshError::Journal)?;
    (options.write)(sent_record.clone())
        .await
        .map_err(OwnedRefreshError::Storage)?;
    let now = (options.clock)().await;
    let sent_raw = sent_record
        .refresh_attempt
        .as_ref()
        .ok_or(OwnedRefreshError::InvalidCredential)?;
    if eligible_attempt(sent_raw, options.origin, owner, token, now.as_ref()).is_none() {
        return Err(OwnedRefreshError::RecoveryExhausted);
    }

    let successor = match (options.rotate)(current.clone(), sent.clone()).await {
        Ok(successor) => successor,
        Err(RotationError::Storage(error)) => return Err(OwnedRefreshError::Storage(error)),
        Err(RotationError::Refused(error))
            if error.status < 500 && error.status != 429 && terminal(error.code.as_str()) =>
        {
            let mut exhausted = attempt.clone();
            exhausted.state = RefreshAttemptState::Exhausted;
            (options.write)(journal(&current, &exhausted).map_err(OwnedRefreshError::Journal)?)
                .await
                .map_err(OwnedRefreshError::Storage)?;
            return Err(OwnedRefreshError::SessionEnded {
                code: error.code,
                device_revoked: revoked(error.code.as_str()),
            });
        }
        // terms_not_accepted (#16992) refuses this transmission without consuming the
        // token: restore the record to what it was before the send (an earlier
        // unanswered attempt, if any, keeps its identity and deadline) and rethrow.
        Err(RotationError::Refused(error))
            if error.status == 403 && error.code.as_str() == "terms_not_accepted" =>
        {
            (options.write)(current.clone())
                .await
                .map_err(OwnedRefreshError::Storage)?;
            return Err(OwnedRefreshError::DefinitiveRefusal(error));
        }
        Err(RotationError::Refused(_) | RotationError::Transport) => {
            let now = (options.clock)().await;
            if eligible_attempt(sent_raw, options.origin, owner, token, now.as_ref()).is_none() {
                return Err(OwnedRefreshError::RecoveryExhausted);
            }
            return Err(OwnedRefreshError::RecoveryPending {
                deadline: attempt.deadline,
            });
        }
    };

    let successor = owned_credential(&successor).ok();
    let valid = successor.as_ref().is_some_and(|next| {
        next.grant.owner.as_ref().is_some_and(|next_owner| {
            owner.same_stable_owner(next_owner)
                && owner.generation.checked_add(1) == Some(next_owner.generation)
                && next.grant.token.refresh_token != *token
                && next.grant.device.id == owner.device_id
        })
    });
    if !valid {
        let now = (options.clock)().await;
        if eligible_attempt(sent_raw, options.origin, owner, token, now.as_ref()).is_none() {
            return Err(OwnedRefreshError::RecoveryExhausted);
        }
        return Err(OwnedRefreshError::RecoveryPending {
            deadline: attempt.deadline,
        });
    }
    let mut received = attempt;
    received.state = RefreshAttemptState::SuccessorReceivedUncommitted;
    (options.write)(journal(&current, &received).map_err(OwnedRefreshError::Journal)?)
        .await
        .map_err(OwnedRefreshError::Storage)?;
    let mut committed = successor.ok_or(OwnedRefreshError::InvalidCredential)?;
    committed.refresh_attempt = None;
    committed.refresh_state = None;
    (options.write)(committed.clone())
        .await
        .map_err(OwnedRefreshError::Storage)?;
    Ok(committed)
}
