use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::*;

type TestCache = BoundedCache<&'static str, usize>;
type Evictions = Arc<Mutex<Vec<(&'static str, usize)>>>;

fn cache(
    ledger: &SharedLedger,
    name: &str,
    max_entries: usize,
    max_bytes: usize,
    max_entry_bytes: Option<usize>,
    evictions: Option<Evictions>,
) -> TestCache {
    let budget = CacheBudget::with_ledger(ledger, name.into(), max_bytes);
    let on_evict = evictions.map(|evictions| {
        Box::new(move |key: &&'static str, value: &usize| {
            evictions
                .lock()
                .expect("evictions mutex")
                .push((*key, *value));
        }) as Box<dyn FnMut(&&'static str, &usize) + Send>
    });
    BoundedCache::with_budget(
        BoundedCacheOptions {
            name: name.into(),
            max_entries,
            max_bytes,
            max_entry_bytes,
            ttl: None,
            size_of: |_, value| *value,
            same_value: |left, right| left == right,
            on_evict,
        },
        budget,
    )
}

#[test]
fn evicts_lru_until_the_per_cache_byte_limit_is_met() {
    let ledger = ledger(2_000);
    let mut cache = cache(&ledger, "lru", 10, 500, Some(500), None);
    for key in ["a", "b", "c"] {
        assert!(cache.set(key, 100));
    }
    assert_eq!(cache.get(&"a"), Some(&100));
    assert!(cache.set("d", 100));
    assert!(!cache.has(&"b"));
    assert!(cache.set("e", 250));
    assert_eq!(
        ["a", "b", "c", "d", "e"].map(|key| cache.has(&key)),
        [false, false, false, true, true],
    );
    assert_eq!(cache.bytes(), 478);
    assert_eq!(snapshot(&ledger).bytes, 478);
}

#[test]
fn refuses_oversized_entries_without_evicting_other_keys() {
    let ledger = ledger(8_000);
    let mut cache = cache(&ledger, "oversize", 10, 8_000, None, None);
    assert!(cache.set("small", 100));
    assert!(!cache.set("large", 1_000));
    assert!(cache.has(&"small"));
    assert!(!cache.has(&"large"));
    assert_eq!(cache.bytes(), 164);
}

#[test]
fn entry_count_and_zero_capacity_are_enforced() {
    let ledger = ledger(1_000);
    let mut limited = cache(&ledger, "count", 1, 500, Some(500), None);
    assert!(limited.set("a", 1));
    assert!(limited.set("b", 1));
    assert!(!limited.has(&"a"));
    assert!(limited.has(&"b"));
    let mut empty = cache(&ledger, "zero", 0, 500, Some(500), None);
    assert!(!empty.set("c", 1));
    assert_eq!(empty.bytes(), 0);

    let disabled_ledger = super::ledger(0);
    let mut disabled = cache(&disabled_ledger, "disabled", 1, 500, Some(500), None);
    assert!(!disabled.set("d", 1));
    assert_eq!(snapshot(&disabled_ledger).bytes, 0);
}

#[test]
fn shared_budget_reclaims_only_the_inserting_cache() {
    let ledger = ledger(1_000);
    let mut first = cache(&ledger, "first", 10, 1_000, Some(1_000), None);
    let mut second = cache(&ledger, "second", 10, 1_000, Some(1_000), None);
    assert!(first.set("held", 536));
    assert!(second.set("old", 236));
    assert!(second.set("new", 236));
    assert!(first.has(&"held"));
    assert!(!second.has(&"old"));
    assert!(second.has(&"new"));
    assert!(!second.set("too-large", 500));
    assert!(second.has(&"new"));
    let totals = snapshot(&ledger);
    assert_eq!(totals.bytes, 900);
    assert_eq!(
        totals
            .caches
            .iter()
            .map(|row| (row.name.as_str(), row.entries, row.bytes))
            .collect::<Vec<_>>(),
        vec![("first", 1, 600), ("second", 1, 300)]
    );
}

#[test]
fn reports_evictions_for_replacement_refusal_delete_and_clear() {
    let ledger = ledger(8_000);
    let evictions: Evictions = Arc::new(Mutex::new(Vec::new()));
    let mut cache = cache(
        &ledger,
        "notifications",
        2,
        8_000,
        None,
        Some(Arc::clone(&evictions)),
    );
    assert!(cache.set("a", 1));
    assert!(cache.set("b", 2));
    assert!(cache.set("c", 3));
    assert!(cache.set("c", 4));
    assert!(cache.set("c", 4));
    assert!(!cache.set("c", 5_000));
    assert!(!cache.has(&"c"));
    assert!(cache.delete(&"b"));
    assert!(cache.set("e", 6));
    assert!(cache.set("f", 7));
    cache.clear();
    assert_eq!(
        *evictions.lock().expect("evictions mutex"),
        vec![("a", 1), ("c", 3), ("c", 4), ("b", 2), ("e", 6), ("f", 7)]
    );
    assert_eq!(snapshot(&ledger).bytes, 0);
}

#[test]
fn expiry_is_lazy_and_has_releases_the_expired_entry() {
    let ledger = ledger(1_000);
    let evictions: Evictions = Arc::new(Mutex::new(Vec::new()));
    let mut cache = cache(
        &ledger,
        "expiry",
        10,
        1_000,
        Some(1_000),
        Some(Arc::clone(&evictions)),
    );
    let elapsed = Arc::new(AtomicU64::new(0));
    let current = Arc::clone(&elapsed);
    let start = Instant::now();
    cache.clock = Box::new(move || start + Duration::from_millis(current.load(Ordering::SeqCst)));
    cache.ttl = Some(Duration::from_millis(1_000));
    assert!(cache.set("a", 10));
    elapsed.store(999, Ordering::SeqCst);
    assert_eq!(cache.get(&"a"), Some(&10));
    elapsed.store(1_000, Ordering::SeqCst);
    assert_eq!(cache.len(), 1);
    assert!(!cache.has(&"a"));
    assert_eq!(cache.bytes(), 0);
    assert_eq!(*evictions.lock().expect("evictions mutex"), vec![("a", 10)]);
}

#[test]
fn dropping_cache_releases_its_entries_and_unregisters_account() {
    let ledger = ledger(1_000);
    let evictions: Evictions = Arc::new(Mutex::new(Vec::new()));
    {
        let mut cache = cache(
            &ledger,
            "temporary",
            2,
            1_000,
            Some(1_000),
            Some(Arc::clone(&evictions)),
        );
        assert!(cache.set("a", 10));
        assert_eq!(snapshot(&ledger).bytes, 74);
    }
    assert_eq!(snapshot(&ledger).bytes, 0);
    assert!(snapshot(&ledger).caches.is_empty());
    assert_eq!(*evictions.lock().expect("evictions mutex"), vec![("a", 10)]);
}

#[test]
fn simultaneous_reservations_never_exceed_the_shared_budget() {
    let ledger = ledger(100);
    let first = CacheBudget::with_ledger(&ledger, "first".into(), 100);
    let second = CacheBudget::with_ledger(&ledger, "second".into(), 100);
    let (ready_tx, ready_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let mut starts = Vec::new();
    let workers: Vec<_> = [first.clone(), second.clone()]
        .into_iter()
        .map(|budget| {
            let (start_tx, start_rx) = mpsc::channel();
            starts.push(start_tx);
            let ready_tx = ready_tx.clone();
            let result_tx = result_tx.clone();
            std::thread::spawn(move || {
                ready_tx.send(()).expect("send readiness");
                start_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("start signal");
                result_tx
                    .send(budget.try_charge(80, 1))
                    .expect("send result");
            })
        })
        .collect();
    for _ in 0..2 {
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker ready");
    }
    for start in starts {
        start.send(()).expect("release worker");
    }
    let successes = (0..2)
        .map(|_| {
            result_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("reservation result")
        })
        .filter(|success| *success)
        .count();
    for worker in workers {
        worker.join().expect("worker joined");
    }
    assert_eq!(successes, 1);
    assert_eq!(snapshot(&ledger).bytes, 80);
    drop((first, second));
    assert_eq!(snapshot(&ledger).bytes, 0);
}

#[test]
fn zero_fractional_and_invalid_environment_budgets_are_distinct() {
    for (value, expected) in [
        ("0", 0),
        ("0.5", MIB / 2),
        ("invalid", 64 * MIB),
        ("-1", 64 * MIB),
    ] {
        let actual = process_env::with_overrides(
            &[("SENPI_TUI_CACHE_BUDGET_MB", Some(value))],
            configured_budget_bytes,
        );
        assert_eq!(actual, expected, "budget {value}");
    }
    assert_eq!(utf16_bytes("a😀界"), 8);
}
