use super::*;
use crate::definition::ToolError;
use crate::grep::native_loader::{NativeGrepSentinelMismatch, verify_native_abi};

#[test]
fn matching_abi_is_accepted() {
    assert_eq!(
        verify_native_abi(maho_grep::NATIVE_GREP_ABI_VERSION),
        Ok(())
    );
}

/// senpi test/grep/native-loader.test.ts: the mismatch names the observed sentinel value.
#[test]
fn mismatched_abi_reports_actual_sentinel() {
    let error = verify_native_abi("0").expect_err("ABI \"0\" must be rejected");
    let expected = NativeGrepSentinelMismatch {
        actual: "0".to_owned(),
    };
    assert_eq!(error, expected);
    let message = error.to_string();
    assert!(message.contains("ABI mismatch"), "{message}");
    assert!(message.contains("__senpiGrepAbi2() === \"0\""), "{message}");
}

/// senpi test/grep/native-loader.test.ts: "native selection does not swallow a sentinel mismatch".
#[test]
fn native_mode_rejects_abi_mismatch() {
    match rg_fallback_for("native", "0") {
        Err(ToolError::Message(message)) => {
            assert!(message.contains("ABI mismatch"), "{message}");
            assert!(message.contains("__senpiGrepAbi2() === \"0\""), "{message}");
        }
        other => panic!("native mode must reject the mismatch, got {other:?}"),
    }
}

/// senpi test/grep/native-loader.test.ts: "auto selection falls back to rg and warns on sentinel mismatch".
#[test]
fn auto_mode_falls_back_to_rg_on_abi_mismatch() {
    assert!(matches!(rg_fallback_for("auto", "0"), Ok(true)));
}

#[test]
fn auto_mode_keeps_native_when_abi_matches() {
    let fallback = rg_fallback_for("auto", maho_grep::NATIVE_GREP_ABI_VERSION);
    assert!(matches!(fallback, Ok(false)));
}
