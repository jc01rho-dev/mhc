//! Port of senpi `anthropic-subscription/sign-in-end.ts` (senpi#5350): when a Claude sign-in ends.
use crate::{
    account_events::emit_provider_account_sign_in_ending,
    provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID,
};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

/// How long before a sign-in ends that the person is told to sign in again.
pub const SIGN_IN_END_WARNING_MS: u64 = 3 * 24 * 60 * 60 * 1_000;

static WARNED: LazyLock<Mutex<HashSet<(String, u64)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn sign_in_ends_soon(ends_at: u64, now: u64) -> bool {
    ends_at.saturating_sub(now) <= SIGN_IN_END_WARNING_MS
}

/// Announces an ending sign-in once per account and end time in this process; a new sign-in moves the end and
/// warns again.
pub fn note_sign_in_end(account: &str, ends_at: Option<u64>, now: u64) {
    let Some(ends_at) = ends_at.filter(|ends_at| sign_in_ends_soon(*ends_at, now)) else {
        return;
    };
    // The guard is dropped before the listeners run.
    let first = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((account.to_owned(), ends_at));
    if first {
        emit_provider_account_sign_in_ending(ANTHROPIC_SUBSCRIPTION_PROVIDER_ID, account, ends_at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_events::{ProviderAccountEvent, provider_account_events};
    use std::sync::Arc;

    #[test]
    fn an_ending_sign_in_is_announced_once_per_account_and_end_time() {
        const NOW: u64 = 1_797_552_000_000;
        const DAY: u64 = 24 * 60 * 60 * 1_000;
        let observed = Arc::new(Mutex::new(Vec::new()));
        let sink = observed.clone();
        let unsubscribe = provider_account_events().subscribe(Arc::new(move |event| {
            if let ProviderAccountEvent::SignInEnding {
                account, ends_at, ..
            } = event
                && account.ends_with("-5350")
            {
                sink.lock()
                    .expect("observed")
                    .push((account.clone(), *ends_at));
            }
        }));
        note_sign_in_end("far-5350", Some(NOW + 10 * DAY), NOW);
        note_sign_in_end("unknown-5350", None, NOW);
        note_sign_in_end("soon-5350", Some(NOW + DAY), NOW);
        note_sign_in_end("soon-5350", Some(NOW + DAY), NOW);
        note_sign_in_end("soon-5350", Some(NOW + 2 * DAY), NOW);
        note_sign_in_end("other-5350", Some(NOW + DAY), NOW);
        unsubscribe();
        assert_eq!(
            *observed.lock().expect("observed"),
            [
                ("soon-5350".to_owned(), NOW + DAY),
                ("soon-5350".to_owned(), NOW + 2 * DAY),
                ("other-5350".to_owned(), NOW + DAY),
            ]
        );
    }
}
