use maho_ai::{
    compat::extension_oauth_types::{OAuthPrompt, OAuthSelectPrompt},
    utils::abort::{AbortSignal, ListenerId},
};
use maho_ext_api::{ExtensionFailure, ExtensionUi, ExtensionUiDialogOptions};
/// The two OAuth prompt callbacks the RPC connection installs (senpi
/// `createRpcLoginPromptCallbacks`): one login-wide signal releases both dialogs.
pub struct RpcLoginPromptCallbacks {
    login: AbortSignal,
    provider: String,
    sink: std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>,
    ui: Option<std::sync::Arc<dyn ExtensionUi>>,
}
impl RpcLoginPromptCallbacks {
    pub fn new(login: AbortSignal) -> Self {
        Self {
            login,
            provider: String::new(),
            sink: std::sync::Arc::new(|_| {}),
            ui: None,
        }
    }
    pub fn with_sink(
        login: AbortSignal,
        provider: String,
        sink: std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>,
        ui: std::sync::Arc<dyn ExtensionUi>,
    ) -> Self {
        Self {
            login,
            provider,
            sink,
            ui: Some(ui),
        }
    }
    pub async fn on_prompt(
        &self,
        ui: &dyn ExtensionUi,
        prompt: OAuthPrompt,
    ) -> Result<String, ExtensionFailure> {
        on_prompt(ui, &self.login, prompt).await
    }
    pub async fn on_select(
        &self,
        ui: &dyn ExtensionUi,
        prompt: OAuthSelectPrompt,
    ) -> Result<Option<String>, ExtensionFailure> {
        on_select(ui, &self.login, prompt).await
    }
}
impl maho_ai::compat::extension_oauth_types::OAuthLoginCallbacks for RpcLoginPromptCallbacks {
    fn on_auth(&self, info: maho_ai::compat::extension_oauth_types::OAuthAuthInfo) {
        (self.sink)(
            serde_json::json!({"type":"auth_login_url","provider":self.provider,"url":info.url}),
        );
    }
    fn on_device_code(&self, info: maho_ai::compat::extension_oauth_types::OAuthDeviceCodeInfo) {
        // senpi#7404: the user code is what the user types on the verification page; the URL alone cannot finish
        // the login. The URL event follows for clients that only open it.
        let mut device_code = serde_json::json!({
            "type":"device_code","provider":self.provider,"userCode":info.user_code,
            "verificationUri":info.verification_uri,
        });
        if let Some(interval) = info.interval_seconds {
            device_code["intervalSeconds"] = interval.into();
        }
        if let Some(expires) = info.expires_in_seconds {
            device_code["expiresInSeconds"] = expires.into();
        }
        (self.sink)(device_code);
        (self.sink)(
            serde_json::json!({"type":"auth_login_url","provider":self.provider,"url":info.verification_uri}),
        );
    }
    // senpi#4436: a progress line (a `provider_login_start` handler's download notice) reaches the client instead
    // of being swallowed, so a long login is not a silent one.
    fn on_progress(&self, message: &str) {
        (self.sink)(serde_json::json!({
            "type":"auth_login_progress","provider":self.provider,"text":message
        }));
    }
    fn on_prompt(&self, prompt: OAuthPrompt) -> maho_ai::types::BoxFuture<'_, String> {
        let ui = self.ui.clone();
        let login = self.login.clone();
        Box::pin(async move {
            match ui {
                Some(ui) => on_prompt(ui.as_ref(), &login, prompt)
                    .await
                    .unwrap_or_default(),
                None => String::new(),
            }
        })
    }
    fn on_select(
        &self,
        prompt: OAuthSelectPrompt,
    ) -> maho_ai::types::BoxFuture<'_, Option<String>> {
        let ui = self.ui.clone();
        let login = self.login.clone();
        Box::pin(async move {
            match ui {
                Some(ui) => on_select(ui.as_ref(), &login, prompt).await.unwrap_or(None),
                None => None,
            }
        })
    }
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.login.clone())
    }
}
struct DialogSignal {
    signal: maho_ext_api::AbortSignal,
    listeners: Vec<(AbortSignal, ListenerId)>,
}
impl DialogSignal {
    fn new(login: &AbortSignal, prompt: Option<&AbortSignal>) -> Self {
        let signal = maho_ext_api::AbortSignal::default();
        let mut listeners = Vec::new();
        for source in std::iter::once(login).chain(prompt) {
            let target = signal.clone();
            let id = source.add_abort_listener(move |_| target.abort());
            listeners.push((source.clone(), id));
            if source.aborted() {
                signal.abort();
            }
        }
        Self { signal, listeners }
    }
}
impl Drop for DialogSignal {
    fn drop(&mut self) {
        for (signal, id) in self.listeners.drain(..) {
            signal.remove_abort_listener(id);
        }
    }
}
pub async fn on_prompt(
    ui: &dyn ExtensionUi,
    login: &AbortSignal,
    prompt: OAuthPrompt,
) -> Result<String, ExtensionFailure> {
    let dialog = DialogSignal::new(login, prompt.signal.as_ref());
    if dialog.signal.is_aborted() {
        return Err(ExtensionFailure::new("Login cancelled"));
    }
    let value = ui
        .input(
            &prompt.message,
            prompt.placeholder.as_deref(),
            ExtensionUiDialogOptions {
                signal: Some(dialog.signal.clone()),
                timeout_ms: None,
                ..Default::default()
            },
        )
        .await;
    if dialog.signal.is_aborted() || value.is_none() {
        return Err(ExtensionFailure::new("Login cancelled"));
    }
    Ok(value.expect("prompt value checked"))
}
pub async fn on_select(
    ui: &dyn ExtensionUi,
    login: &AbortSignal,
    prompt: OAuthSelectPrompt,
) -> Result<Option<String>, ExtensionFailure> {
    let dialog = DialogSignal::new(login, prompt.signal.as_ref());
    if dialog.signal.is_aborted() {
        return Err(ExtensionFailure::new("Login cancelled"));
    }
    let labels = prompt
        .options
        .iter()
        .map(|option| option.label.clone())
        .collect::<Vec<_>>();
    let value = ui
        .select(
            &prompt.message,
            &labels,
            ExtensionUiDialogOptions {
                signal: Some(dialog.signal.clone()),
                timeout_ms: None,
                ..Default::default()
            },
        )
        .await;
    if dialog.signal.is_aborted() {
        return Err(ExtensionFailure::new("Login cancelled"));
    }
    Ok(value.and_then(|label| {
        prompt
            .options
            .iter()
            .find(|option| option.label == label)
            .map(|option| option.id.clone())
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::utils::abort::AbortController;
    #[test]
    fn either_abort_source_releases_dialog() {
        let login = AbortController::new();
        let prompt = AbortController::new();
        let dialog = DialogSignal::new(&login.signal(), Some(&prompt.signal()));
        prompt.abort(None);
        assert!(dialog.signal.is_aborted());
        assert!(!login.signal().aborted());
        let login = AbortController::new();
        let dialog = DialogSignal::new(&login.signal(), None);
        login.abort(None);
        assert!(dialog.signal.is_aborted());
    }
    #[test]
    fn already_aborted_source_is_observed() {
        let source = AbortController::new();
        source.abort(None);
        assert!(
            DialogSignal::new(&source.signal(), None)
                .signal
                .is_aborted()
        );
    }
    // senpi#4436: a progress line reaches the client as `auth_login_progress` instead of being swallowed.
    #[test]
    fn progress_lines_reach_the_client() {
        use maho_ai::compat::extension_oauth_types::OAuthLoginCallbacks;
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = std::sync::Arc::clone(&sent);
        let callbacks = RpcLoginPromptCallbacks {
            login: AbortController::new().signal(),
            provider: "anthropic-subscription".into(),
            sink: std::sync::Arc::new(move |record| {
                sink.lock().unwrap().push(record);
            }),
            ui: None,
        };
        callbacks.on_progress("downloading 40%");
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            [serde_json::json!({
                "type":"auth_login_progress","provider":"anthropic-subscription","text":"downloading 40%"
            })]
        );
    }
    // senpi#7404 (rpc-auth-and-connection-handler.test.ts): a device-code login emits its user code before the
    // verification URL.
    #[test]
    fn emits_the_device_code_with_its_user_code_before_the_verification_url() {
        use maho_ai::compat::extension_oauth_types::{OAuthDeviceCodeInfo, OAuthLoginCallbacks};
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = std::sync::Arc::clone(&sent);
        let callbacks = RpcLoginPromptCallbacks {
            login: AbortController::new().signal(),
            provider: "github-copilot".into(),
            sink: std::sync::Arc::new(move |record| {
                sink.lock().unwrap().push(record);
            }),
            ui: None,
        };
        callbacks.on_device_code(OAuthDeviceCodeInfo {
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://github.com/login/device".into(),
            interval_seconds: Some(5),
            expires_in_seconds: Some(900),
        });
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            [
                serde_json::json!({
                    "type":"device_code","provider":"github-copilot","userCode":"ABCD-EFGH",
                    "verificationUri":"https://github.com/login/device","intervalSeconds":5,"expiresInSeconds":900
                }),
                serde_json::json!({
                    "type":"auth_login_url","provider":"github-copilot","url":"https://github.com/login/device"
                }),
            ]
        );
    }
}
