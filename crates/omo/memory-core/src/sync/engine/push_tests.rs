use super::*;
use crate::sync::engine::test_device::{Device, device};

#[test]
fn backoff_window_doubles_to_the_cap_with_upper_half_jitter() {
    assert_eq!(stale_backoff_ms(0, &|| 0.0), 125);
    assert_eq!(stale_backoff_ms(0, &|| 0.999_999), 249);
    assert_eq!(stale_backoff_ms(1, &|| 0.0), 250);
    assert_eq!(stale_backoff_ms(5, &|| 0.0), 4_000);
    assert_eq!(stale_backoff_ms(40, &|| 0.0), 4_000);
    assert_eq!(stale_backoff_ms(40, &|| 0.5), 6_000);
}

#[test]
fn system_random_is_a_unit_interval_draw() {
    let draw = system_random();
    assert!((0.0..1.0).contains(&draw));
}

fn run(device: &Device) -> Result<PushOutcome, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    Ok(local.block_on(&runtime, push(&device.deps, &device.journal))?)
}

#[test]
fn a_small_batch_on_a_service_that_takes_it_inline_is_one_request()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(1024, 64)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    // One request: no reservation and no upload, the object in the append.
    assert_eq!(device.calls(), (0, 0, 1));
    assert_eq!(device.wire.inline_appends.get(), 1);
    Ok(())
}

#[test]
fn a_service_without_inline_support_still_gets_the_three_step_path()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(0, 64)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.calls(), (1, 1, 1));
    assert_eq!(device.wire.inline_appends.get(), 0);
    Ok(())
}

#[test]
fn a_batch_over_the_inline_bound_goes_through_the_upload_form()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(128, 256)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.calls(), (1, 1, 1));
    assert_eq!(device.wire.inline_appends.get(), 0);
    Ok(())
}

#[test]
fn a_second_push_hands_the_chain_what_it_sent_instead_of_re_sealing()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(0, 64)?;
    device.pending("first.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.sealer.seals.get(), 1);
    let first = device.sealer.appended.borrow().clone();
    assert_eq!(first.len(), 1);
    assert_eq!((first[0].seq, first[0].base_seq, first[0].epoch), (1, 0, 1));
    device.pending("second.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.sealer.seals.get(), 2);
    let appended = device.sealer.appended.borrow().clone();
    let second = appended.last().ok_or("no second append")?;
    // The next seal sits on the head the last append reported: the journal applied it.
    assert_eq!((second.seq, second.base_seq), (2, 1));
    assert_eq!(device.journal.state()?.applied, 2);
    Ok(())
}
