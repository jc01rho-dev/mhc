#[derive(Debug, thiserror::Error)]
pub enum WebfetchError {
    #[error("{0}")]
    InvalidUrl(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    ResponseTooLarge(String),
    #[error("{0}")]
    Abort(String),
    #[error("{0}")]
    Transport(String),
    /// senpi `WebfetchSourceDeniedError` (senpi#7359): the response is not source content.
    #[error("{0}")]
    SourceDenied(String),
}
