#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeGrepSentinelMismatch {
    pub actual: String,
}
impl std::fmt::Display for NativeGrepSentinelMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Native grep ABI mismatch in maho-grep: expected __senpiGrepAbi2() === \"{}\" and a grep function, got __senpiGrepAbi2() === \"{}\"",
            maho_grep::NATIVE_GREP_ABI_VERSION,
            self.actual
        )
    }
}
pub fn verify_native_abi(actual: &str) -> Result<(), NativeGrepSentinelMismatch> {
    if actual == maho_grep::NATIVE_GREP_ABI_VERSION {
        Ok(())
    } else {
        Err(NativeGrepSentinelMismatch {
            actual: actual.to_string(),
        })
    }
}
