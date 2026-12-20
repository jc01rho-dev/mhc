//! Port of interactive/login-outcome.ts.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Oauth,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginFailure {
    Cancelled,
    Abort { message: String },
    CredentialSynchronization { message: String },
    Failed { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Status,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFailureNotice {
    pub level: NoticeLevel,
    pub message: String,
}

pub const LOGIN_CANCELLED_NOTICE: &str = "Login cancelled";

pub(crate) fn should_select_login_default(
    previous: &maho_ai::types::Model,
    current: &maho_ai::types::Model,
    previous_session: &str,
    current_session: &str,
) -> bool {
    previous.provider == "unknown"
        && previous.id == "unknown"
        && previous == current
        && previous_session == current_session
}

pub(crate) fn select_login_default<'a>(
    models: impl IntoIterator<Item = &'a maho_ai::types::Model>,
    provider: &str,
    default_id: Option<&str>,
) -> Option<&'a maho_ai::types::Model> {
    let mut first = None;
    for model in models {
        first.get_or_insert(model);
        if Some(model.id.as_str()) == default_id {
            return Some(model);
        }
    }
    if provider == "radius" { first } else { None }
}

pub fn is_login_cancellation(error: Option<&LoginFailure>) -> bool {
    match error {
        None | Some(LoginFailure::Cancelled | LoginFailure::Abort { .. }) => true,
        Some(
            LoginFailure::CredentialSynchronization { message } | LoginFailure::Failed { message },
        ) => message == LOGIN_CANCELLED_NOTICE,
    }
}

pub fn describe_login_failure(
    error: Option<&LoginFailure>,
    provider: &str,
    method: LoginMethod,
) -> LoginFailureNotice {
    if is_login_cancellation(error) {
        return LoginFailureNotice {
            level: NoticeLevel::Status,
            message: LOGIN_CANCELLED_NOTICE.into(),
        };
    }
    let message = match error {
        Some(LoginFailure::CredentialSynchronization { message }) => {
            let done = match method {
                LoginMethod::Oauth => format!("Logged in to {provider}"),
                LoginMethod::ApiKey => format!("Saved API key for {provider}"),
            };
            format!("{done}, but local model state could not be synchronized: {message}")
        }
        Some(LoginFailure::Failed { message }) => {
            let failed = match method {
                LoginMethod::Oauth => format!("Failed to login to {provider}"),
                LoginMethod::ApiKey => format!("Failed to save API key for {provider}"),
            };
            format!("{failed}: {message}")
        }
        None | Some(LoginFailure::Cancelled | LoginFailure::Abort { .. }) => {
            LOGIN_CANCELLED_NOTICE.into()
        }
    };
    LoginFailureNotice {
        level: NoticeLevel::Error,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshed_radius_catalog_prefers_the_default_then_falls_back_to_catalog_order() {
        let mut fast = maho_ai::providers::radius_models::radius_models()
            .into_iter()
            .next()
            .expect("radius model");
        fast.id = "fast".into();
        let mut default = fast.clone();
        default.id = maho_core::model_resolver::DEFAULT_MODEL_PER_PROVIDER
            .iter()
            .find(|(provider, _)| *provider == "radius")
            .map(|(_, id)| (*id).to_owned())
            .expect("radius default");
        let catalog = [fast.clone(), default.clone()];
        assert_eq!(
            select_login_default(catalog.iter(), "radius", Some(&default.id))
                .map(|model| &model.id),
            Some(&default.id)
        );
        assert_eq!(
            select_login_default([&fast], "radius", Some(&default.id)).map(|model| &model.id),
            Some(&fast.id)
        );
    }

    #[test]
    fn a_model_selected_during_login_is_not_replaced() {
        let mut previous = maho_ai::providers::radius_models::radius_models()
            .into_iter()
            .next()
            .expect("radius model");
        previous.provider = "unknown".into();
        previous.id = "unknown".into();
        let mut selected = previous.clone();
        selected.id = "chosen".into();
        assert!(should_select_login_default(
            &previous, &previous, "one", "one"
        ));
        assert!(!should_select_login_default(
            &previous, &selected, "one", "one"
        ));
        assert!(!should_select_login_default(
            &previous, &previous, "one", "two"
        ));
    }

    #[test]
    fn classifies_cancellation_and_provider_failures() {
        assert!(is_login_cancellation(None));
        assert!(is_login_cancellation(Some(&LoginFailure::Abort {
            message: "aborted".into()
        })));
        assert!(is_login_cancellation(Some(&LoginFailure::Failed {
            message: LOGIN_CANCELLED_NOTICE.into()
        })));
        assert!(!is_login_cancellation(Some(&LoginFailure::Failed {
            message: "invalid_grant".into()
        })));
        assert_eq!(
            describe_login_failure(
                Some(&LoginFailure::Failed {
                    message: "fetch failed".into()
                }),
                "OpenAI",
                LoginMethod::ApiKey
            ),
            LoginFailureNotice {
                level: NoticeLevel::Error,
                message: "Failed to save API key for OpenAI: fetch failed".into()
            }
        );
    }

    #[test]
    fn preserves_credential_synchronization_message() {
        let notice = describe_login_failure(
            Some(&LoginFailure::CredentialSynchronization {
                message: "disk on fire".into(),
            }),
            "ChatGPT Subscription",
            LoginMethod::Oauth,
        );
        assert_eq!(notice.level, NoticeLevel::Error);
        assert_eq!(
            notice.message,
            "Logged in to ChatGPT Subscription, but local model state could not be synchronized: disk on fire"
        );
    }
}
