//! The thread operation codes against the SDK contract (omo 03c942c90b): the codes a thread operation may choose are
//! the wire codes minus the five the SDK contract holds as `NoProducer`. The two surfaces must agree, or a thread
//! operation could emit a code the SDK documents as having no producer, or lose a code it still produces.

use maho_omo_gateway::thread::errors::THREAD_ERROR_CODES;
use maho_omo_gateway::thread::operation_errors::{
    THREAD_OPERATION_ERROR_CODES, THREAD_WIRE_ONLY_CODES, ThreadOperationErrorCode,
    is_thread_operation_error_code, thread_operation_failure,
};
use omo_sdk_contract::HeldCode;
use omo_sdk_contract::codes::held_code;

#[test]
fn active_thread_codes_exclude_only_the_sdk_contract_non_producers() {
    for code in THREAD_ERROR_CODES {
        let held_as_no_producer = matches!(held_code(code), Some(HeldCode::NoProducer { .. }));
        assert_eq!(
            is_thread_operation_error_code(code),
            !held_as_no_producer,
            "operation set and SDK contract disagree on {code}"
        );
    }
}

#[test]
fn wire_only_codes_are_exactly_the_sdk_contract_non_producers() {
    let held: Vec<&str> = THREAD_ERROR_CODES
        .iter()
        .copied()
        .filter(|code| matches!(held_code(code), Some(HeldCode::NoProducer { .. })))
        .collect();
    assert_eq!(held, THREAD_WIRE_ONLY_CODES);
    for code in THREAD_WIRE_ONLY_CODES {
        assert!(THREAD_ERROR_CODES.contains(&code));
        assert!(ThreadOperationErrorCode::parse(code).is_none());
        assert!(!THREAD_OPERATION_ERROR_CODES.contains(&code));
    }
}

#[test]
fn operation_codes_parse_and_keep_wire_order() {
    for code in THREAD_OPERATION_ERROR_CODES {
        let parsed = ThreadOperationErrorCode::parse(code)
            .unwrap_or_else(|| panic!("operation code did not parse: {code}"));
        assert_eq!(parsed.as_str(), *code);
        assert_eq!(parsed.to_string(), *code);
    }
    assert!(ThreadOperationErrorCode::parse("nope").is_none());

    let positions: Vec<usize> = THREAD_OPERATION_ERROR_CODES
        .iter()
        .map(|code| {
            THREAD_ERROR_CODES
                .iter()
                .position(|wire| wire == code)
                .unwrap_or_else(|| panic!("operation code not in the wire list: {code}"))
        })
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(THREAD_OPERATION_ERROR_CODES.contains(&"target_retired"));

    let ok = thread_operation_failure("target_retired", "retired", "use successor", None);
    assert_eq!(ok.code.as_str(), "target_retired");
    for code in THREAD_WIRE_ONLY_CODES {
        let panicked =
            std::panic::catch_unwind(|| thread_operation_failure(code, "wire", "only", None));
        assert!(panicked.is_err(), "{code} must not be produced locally");
    }
}
