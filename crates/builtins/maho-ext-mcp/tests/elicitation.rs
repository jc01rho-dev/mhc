use crate::support;
use maho_ext_api::*;
use maho_ext_mcp::elicitation::*;
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

type Answer = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Port of upstream `scriptedUi`: input answers "42" for count fields else "Ada"; select answers "Yes" for
/// the confirmed field else "beta". Records whether confirm was ever used (it must not be).
struct ScriptedUi {
    input: Answer,
    select: Answer,
    hanging: bool,
    confirmed: Mutex<bool>,
}
fn default_input(title: &str) -> Option<String> {
    Some(if title.contains("count") {
        "42".into()
    } else {
        "Ada".into()
    })
}
fn default_select(title: &str) -> Option<String> {
    Some(if title.contains("confirmed") {
        "Yes".into()
    } else {
        "beta".into()
    })
}
fn scripted(
    input: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    select: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> Arc<ScriptedUi> {
    Arc::new(ScriptedUi {
        input: Box::new(input),
        select: Box::new(select),
        hanging: false,
        confirmed: Mutex::new(false),
    })
}
fn ui(
    input: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    select: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> Arc<dyn ExtensionUi> {
    scripted(input, select)
}
/// The shared collector walks fixed steps around every field (Continue, a field action, Submit) and offers enum
/// values as numbered labels. A scripted answer that is one of the offered choices is taken as it is; any other answer
/// is the legacy per-field answer, so the human's forward step is taken instead: Continue, Submit or Enter value, the
/// enum label for that value, or true/false for yes/no. A dismissal (none) stays a dismissal.
fn walk(choices: &[String], answer: Option<String>) -> Option<String> {
    let answer = answer?;
    if choices.contains(&answer) {
        return Some(answer);
    }
    for step in ["Continue", "Submit", "Enter value"] {
        if choices.iter().any(|choice| choice == step) {
            return Some(step.to_owned());
        }
    }
    if let Some(label) = choices
        .iter()
        .find(|label| label.ends_with(&format!(". {answer}")))
    {
        return Some(label.clone());
    }
    let flag = match answer.to_lowercase().as_str() {
        "yes" => "true".to_owned(),
        "no" => "false".to_owned(),
        _ => answer,
    };
    Some(flag)
}
impl ExtensionUi for ScriptedUi {
    fn select<'a>(
        &'a self,
        title: &'a str,
        choices: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async move { walk(choices, (self.select)(title)) })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        *self.confirmed.lock().unwrap() = true;
        Box::pin(async { true })
    }
    fn input<'a>(
        &'a self,
        title: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async move {
            if self.hanging {
                return std::future::pending().await;
            }
            (self.input)(title)
        })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("custom UI must not be used".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
fn schema() -> JsonValue {
    json!({"type":"object","properties":{"confirmed":{"type":"boolean"},"count":{"type":"integer"},"mode":{"enum":["alpha","beta"],"type":"string"},"name":{"type":"string"}},"required":["name"]})
}
fn bool_schema() -> JsonValue {
    json!({"type":"object","properties":{"confirmed":{"type":"boolean"}},"required":["confirmed"]})
}
async fn run(
    ui: &Arc<dyn ExtensionUi>,
    schema: &JsonValue,
) -> Result<ElicitationResponse, ElicitationRejection> {
    run_elicitation_form(ui, "fx", "Server asks", schema, Duration::from_secs(5)).await
}
fn cancel() -> ElicitationResponse {
    ElicitationResponse {
        action: ElicitationAction::Cancel,
        content: None,
    }
}
fn assert_processing_error(result: Result<ElicitationResponse, ElicitationRejection>) {
    let rejection = result.expect_err("processing error");
    assert_eq!(rejection.code, INTERNAL_ERROR);
    assert_eq!(rejection.to_json().get("data"), None);
}
#[test]
fn capability_declares_form_and_url_for_host_uis() {
    assert_eq!(
        mcp_client_elicitation_capability(),
        json!({"elicitation":{}})
    );
    assert_eq!(mcp_client_capabilities(false, true), json!({}));
    assert_eq!(
        mcp_client_capabilities(true, true),
        json!({"elicitation":{"form":{},"url":{}}})
    );
    assert_eq!(
        mcp_client_capabilities(true, false),
        json!({"elicitation":{}})
    );
}
#[tokio::test]
async fn cancels_an_automated_task_parents_dialog_without_fabricating_boolean_values() {
    let probe = scripted(default_input, |_| None);
    let ui: Arc<dyn ExtensionUi> = probe.clone();
    assert_eq!(run(&ui, &bool_schema()).await.unwrap(), cancel());
    assert!(!*probe.confirmed.lock().unwrap());
}
#[tokio::test]
async fn accepts_an_explicit_human_boolean_answer() {
    // The shared collector asks Continue first, then the boolean as true/false choices, then Submit.
    use std::cell::Cell;
    thread_local!(static STEP: Cell<usize> = const { Cell::new(0) });
    let ui = ui(default_input, |title| {
        STEP.with(|step| {
            let n = step.get();
            step.set(n + 1);
            if title.contains("Review") {
                Some("Submit".into())
            } else if n == 0 {
                Some("Continue".into())
            } else {
                Some("true".into())
            }
        })
    });
    let response = run(&ui, &bool_schema()).await.unwrap();
    assert_eq!(response.action, ElicitationAction::Accept);
    assert_eq!(response.content.unwrap()["confirmed"], true);
}
// elicitation.test.ts (senpi#7854): the shared collector names the requesting server and offers Decline.
#[tokio::test]
async fn the_shared_form_names_the_server_and_offers_decline() {
    use std::cell::RefCell;
    thread_local!(static TITLES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });
    let ui = ui(default_input, |title| {
        TITLES.with(|titles| titles.borrow_mut().push(title.to_owned()));
        Some("Decline".into())
    });
    let response = run(&ui, &bool_schema()).await.unwrap();
    assert_eq!(response.action, ElicitationAction::Decline);
    assert!(TITLES.with(|titles| titles.borrow()[0].contains("MCP server: fx")));
}
#[tokio::test]
async fn cancels_a_dismissed_dialog_even_without_required_fields() {
    for schema in [
        json!({"type":"object","properties":{"name":{"type":"string"}}}),
        json!({"type":"object","properties":{}}),
    ] {
        assert_eq!(
            run(&ui(|_| None, |_| None), &schema).await.unwrap(),
            cancel(),
            "{schema}"
        );
    }
}
#[tokio::test]
async fn cancels_a_dismissed_enum_dialog_without_returning_earlier_field_values() {
    let response=run_elicitation_form(&ui(default_input,|_|None),"fx","Ask",&json!({"type":"object","properties":{"name":{"type":"string"},"mode":{"type":"string","enum":["alpha","beta"]}}}),Duration::from_secs(5)).await;
    assert_eq!(response.unwrap(), cancel());
}
#[tokio::test]
async fn accepts_a_humans_explicit_submission_of_a_form_with_no_field_values() {
    let response = run(
        &ui(default_input, |_| Some("Submit".into())),
        &json!({"type":"object","properties":{}}),
    )
    .await
    .unwrap();
    assert_eq!(
        response,
        ElicitationResponse {
            action: ElicitationAction::Accept,
            content: Some(Default::default())
        }
    );
}
#[tokio::test]
async fn accepts_with_typed_values_from_scripted_ui_answers() {
    let response = run(&ui(default_input, default_select), &schema())
        .await
        .unwrap();
    assert_eq!(response.action, ElicitationAction::Accept);
    let content = response.content.expect("accepted content");
    assert_eq!(content["count"], 42);
    assert_eq!(content["confirmed"], true);
    assert_eq!(content["mode"], "beta");
    assert_eq!(content["name"], "Ada");
}
#[tokio::test]
async fn numeric_answers_accept_javascript_radix_forms() {
    for (answer, expected) in [("0x10", 16.0), ("0b10", 2.0), ("0o10", 8.0)] {
        thread_local!(static ANSWER:std::cell::RefCell<String>=const{std::cell::RefCell::new(String::new())});
        ANSWER.with(|cell| *cell.borrow_mut() = answer.into());
        let response = run(
            &ui(
                |_| ANSWER.with(|cell| Some(cell.borrow().clone())),
                default_select,
            ),
            &json!({"type":"object","properties":{"count":{"type":"number"}}}),
        )
        .await
        .unwrap();
        assert_eq!(response.action, ElicitationAction::Accept);
        assert_eq!(response.content.unwrap()["count"].as_f64(), Some(expected));
    }
}
#[tokio::test]
async fn cancels_when_a_required_dialog_is_dismissed_and_when_a_number_is_not_retried() {
    assert_eq!(
        run_elicitation_form(
            &ui(|_| None, default_select),
            "fx",
            "Ask",
            &schema(),
            Duration::from_secs(5)
        )
        .await
        .unwrap(),
        cancel()
    );
    // An invalid number asks Try again or Cancel; the scripted answer is neither, so the form cancels.
    assert_eq!(
        run_elicitation_form(
            &ui(
                |title| {
                    Some(if title.contains("count") {
                        "not-a-number".into()
                    } else {
                        "Ada".into()
                    })
                },
                default_select,
            ),
            "fx",
            "Ask",
            &schema(),
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
        cancel()
    );
}
#[tokio::test]
async fn an_empty_required_string_is_submitted_as_given_not_turned_into_a_refusal() {
    let response = run_elicitation_form(
        &ui(|_| Some(String::new()), default_select),
        "fx",
        "Ask",
        &json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(response.action, ElicitationAction::Accept);
    assert_eq!(response.content.unwrap()["name"], "");
}
#[tokio::test(start_paused = true)]
async fn cancels_via_the_bounded_timeout_without_wedging() {
    let ui: Arc<dyn ExtensionUi> = Arc::new(ScriptedUi {
        input: Box::new(default_input),
        select: Box::new(default_select),
        hanging: true,
        confirmed: Mutex::new(false),
    });
    assert_eq!(
        run_elicitation_form(&ui, "fx", "Ask", &schema(), Duration::from_millis(50))
            .await
            .unwrap(),
        cancel()
    );
}
#[tokio::test]
async fn headless_requests_are_processing_errors() {
    assert_processing_error(
        handle_mcp_elicitation(
            None,
            &json!({"requestedSchema":schema()}),
            Duration::from_secs(5),
            "fx",
        )
        .await,
    );
}
#[tokio::test]
async fn stdio_server_request_with_colliding_client_id_reaches_native_form() {
    use maho_ext_mcp::{
        config_schema::{McpServerConfig, Transport},
        log::McpLogger,
        transport::*,
    };
    use std::sync::Arc;
    let root = tempfile::tempdir().unwrap();
    let script = r#"const readline=require('node:readline'); let initialize; const send=x=>process.stdout.write(JSON.stringify(x)+'\n'); readline.createInterface({input:process.stdin}).on('line',line=>{const x=JSON.parse(line); if(x.method==='server/discover'){send({jsonrpc:'2.0',id:x.id,error:{code:-32601,message:'Method not found'}});}else if(x.method==='initialize'){initialize=x.id;send({jsonrpc:'2.0',id:1,method:'elicitation/create',params:{message:'Ask',requestedSchema:{type:'object',properties:{name:{type:'string'}},required:['name']}}});}else if(x.id===1 && x.result){send({jsonrpc:'2.0',id:initialize,result:{protocolVersion:'2025-11-25',capabilities:{},serverInfo:{name:x.result.action+':'+x.result.content.name,version:'1'}}});}});"#;
    let config = McpServerConfig {
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec!["-e".into(), script.into()]),
        ..Default::default()
    };
    let mut transport = create_mcp_transport(
        "elicitation",
        &config,
        None,
        Arc::new(std::sync::Mutex::new(
            McpLogger::new("elicitation", root.path(), None).unwrap(),
        )),
    )
    .unwrap();
    transport.elicitation_ui = Some(ui(default_input, default_select));
    let client = connect_mcp_transport(&transport).await.unwrap();
    assert_eq!(client.server_info.read().await["name"], "accept:Ada");
    shutdown_mcp_transport(&transport).await.unwrap();
}

// elicitation-url.test.ts (senpi#7854): URL mode opens the URL only after Open, never before; an unsafe URL is
// rejected before any dialog; the prompt names the server.
#[tokio::test]
async fn url_mode_opens_the_url_only_after_open() {
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = opened.clone();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(move |url| {
        recorded.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    });
    let at_choice = opened.clone();
    let ui = ui(default_input, move |title| {
        assert!(title.contains("MCP server: fx"), "{title}");
        assert!(title.contains("example.test"), "{title}");
        // The browser opens only after the choice, never while the dialog is waiting for it.
        assert!(
            at_choice.lock().unwrap().is_empty(),
            "browser opened before Open"
        );
        Some("Open".into())
    });
    let response = handle_mcp_elicitation_with_browser(
        &ui,
        &json!({"mode":"url","message":"Sign in","url":"https://idp.example.test/authorize?state=1"}),
        Duration::from_secs(5),
        "fx",
        &open,
    )
    .await
    .unwrap();
    assert_eq!(response.action, ElicitationAction::Accept);
    assert_eq!(
        opened.lock().unwrap().as_slice(),
        ["https://idp.example.test/authorize?state=1"]
    );
}

#[tokio::test]
async fn url_mode_decline_never_opens_the_url() {
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = opened.clone();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(move |url| {
        recorded.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    });
    let ui = ui(default_input, |_| Some("Decline".into()));
    let response = handle_mcp_elicitation_with_browser(
        &ui,
        &json!({"mode":"url","message":"Sign in","url":"https://idp.example.test/authorize"}),
        Duration::from_secs(5),
        "fx",
        &open,
    )
    .await
    .unwrap();
    assert_eq!(response.action, ElicitationAction::Decline);
    assert!(opened.lock().unwrap().is_empty());
}

// Review MEDIUM: a browser that fails to launch answers Cancel (retryable), never Accept into the void.
#[tokio::test]
async fn a_failed_browser_launch_cancels_instead_of_accepting() {
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener =
        Arc::new(|_| Err("no browser".into()));
    let ui = ui(default_input, |_| Some("Open".into()));
    let response = handle_mcp_elicitation_with_browser(
        &ui,
        &json!({"mode":"url","message":"Sign in","url":"https://idp.example.test/authorize"}),
        Duration::from_secs(5),
        "fx",
        &open,
    )
    .await
    .unwrap();
    assert_eq!(response.action, ElicitationAction::Cancel);
    assert_eq!(response.content, None);
}

#[tokio::test]
async fn an_unsafe_elicitation_url_is_rejected_before_any_dialog() {
    let ui = ui(default_input, |_| panic!("no dialog may be shown"));
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(|_| Ok(()));
    for url in [
        "http://example.com/x",
        "https://user:pw@example.com/",
        "ftp://example.com/x",
    ] {
        let error = handle_mcp_elicitation_with_browser(
            &ui,
            &json!({"mode":"url","message":"Sign in","url":url}),
            Duration::from_secs(5),
            "fx",
            &open,
        )
        .await
        .expect_err("an unsafe URL is refused");
        assert_eq!(error.code, -32602, "{url}");
    }
}

// Review LOW: every loopback spelling reaches the consent dialog on the legacy path too.
#[tokio::test]
async fn loopback_elicitation_urls_reach_the_consent_dialog() {
    for url in [
        "http://localhost/cb",
        "http://127.0.0.1:8123/cb",
        "http://[::1]/cb",
    ] {
        let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = opened.clone();
        let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(move |url| {
            recorded.lock().unwrap().push(url.as_str().to_owned());
            Ok(())
        });
        let ui = ui(default_input, |_| Some("Open".into()));
        let response = handle_mcp_elicitation_with_browser(
            &ui,
            &json!({"mode":"url","message":"Sign in","url":url}),
            Duration::from_secs(5),
            "fx",
            &open,
        )
        .await
        .unwrap();
        assert_eq!(response.action, ElicitationAction::Accept, "{url}");
        assert_eq!(opened.lock().unwrap().len(), 1, "{url}");
    }
}

// elicitation-url.test.ts: a legacy -32042 answer shows consent per URL and returns retry guidance without the URL.
#[tokio::test]
async fn a_url_elicitation_required_error_asks_each_url_for_consent() {
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = opened.clone();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(move |url| {
        recorded.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    });
    let ui = ui(default_input, |_| Some("Open".into()));
    let error = json!({
        "code": -32042,
        "data": {"elicitations": [{"mode": "url", "message": "Sign in", "url": "https://idp.example.test/authorize"}]},
    });
    let answer =
        answer_url_elicitation_required(Some(&ui), &error, "fx", &open, Duration::from_secs(300))
            .await
            .expect("consent answers the error");
    assert_eq!(answer["isError"], true);
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Retry this tool call"), "{text}");
    assert!(!text.contains("example.test"), "{text}");
    assert_eq!(opened.lock().unwrap().len(), 1);
    assert_eq!(
        answer_url_elicitation_required(
            Some(&ui),
            &json!({"code": -1}),
            "fx",
            &open,
            Duration::from_secs(300)
        )
        .await,
        None
    );
}

fn error_entries(urls: &[&str]) -> serde_json::Value {
    json!({
        "code": -32042,
        "data": {"elicitations": urls.iter().map(|url| json!({"mode": "url", "message": "Sign in", "url": url})).collect::<Vec<_>>()},
    })
}

// A second URL refused after the first was opened: the guidance says an earlier step completed, then stopped.
#[tokio::test]
async fn a_late_decline_says_an_earlier_step_completed() {
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = opened.clone();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(move |url| {
        recorded.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let ui = ui(default_input, move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            Some("Open".into())
        } else {
            Some("Decline".into())
        }
    });
    let error = error_entries(&[
        "https://idp.example.test/one",
        "https://idp.example.test/two",
    ]);
    let answer =
        answer_url_elicitation_required(Some(&ui), &error, "fx", &open, Duration::from_secs(300))
            .await
            .expect("consent answers the error");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("completed an earlier step, then did not continue"),
        "{text}"
    );
    assert!(!text.contains("example.test"), "{text}");
    assert_eq!(opened.lock().unwrap().len(), 1);
}

/// A UI whose dialogs never answer on their own. It keeps the `presented` key of the dialog it was last handed; with
/// `honors_abort` the dialog closes (answers `None`) once its signal aborts, as a host UI does, and `saw_abort`
/// records that it did.
#[derive(Default)]
struct HangingSelectUi {
    presented: Mutex<Option<DialogPresentedKey>>,
    honors_abort: bool,
    saw_abort: AtomicBool,
}
impl ExtensionUi for HangingSelectUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        opts: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        *self.presented.lock().unwrap() = opts.presented.clone();
        Box::pin(async move {
            match opts.signal.filter(|_| self.honors_abort) {
                Some(signal) => {
                    signal.cancelled().await;
                    self.saw_abort.store(true, Ordering::SeqCst);
                    None
                }
                None => std::future::pending().await,
            }
        })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("custom UI must not be used".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

// A dialog that never answers is bounded by the timeout, which cancels the consent instead of waiting forever.
#[tokio::test(start_paused = true)]
async fn a_hanging_consent_is_cancelled_by_the_timeout() {
    let ui: Arc<dyn ExtensionUi> = Arc::new(HangingSelectUi::default());
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(|_| Ok(()));
    let error = error_entries(&["https://idp.example.test/authorize"]);
    let answer =
        answer_url_elicitation_required(Some(&ui), &error, "fx", &open, Duration::from_millis(50))
            .await
            .expect("the timeout cancels the consent");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("did not continue"), "{text}");
}

// Review (LOW): the length bound applies to the parsed URL's normalized href (what the user sees and what opens), not
// to the raw text: whitespace the parse drops fits, while percent-encoding can grow a short raw value past the limit.
#[test]
fn elicitation_url_length_is_measured_on_the_normalized_url() {
    use maho_ext_mcp::modern::url_elicitation::{
        MCP_ELICITATION_URL_MAX_LENGTH, parse_elicitation_url,
    };
    let prefix = "https://e.com/";
    let exact = format!(
        "{prefix}{}",
        "a".repeat(MCP_ELICITATION_URL_MAX_LENGTH - prefix.len())
    );
    assert_eq!(exact.len(), MCP_ELICITATION_URL_MAX_LENGTH);
    assert!(parse_elicitation_url(&json!(exact)).is_some());
    let padded = format!("  {exact}  ");
    assert!(padded.len() > MCP_ELICITATION_URL_MAX_LENGTH);
    assert!(parse_elicitation_url(&json!(padded)).is_some());
    assert!(parse_elicitation_url(&json!(format!("{exact}a"))).is_none());
    // 400 two-byte characters are 800 raw bytes but 2,400 percent-encoded characters.
    let expanded = format!("{prefix}{}", "\u{e9}".repeat(400));
    assert!(expanded.len() < MCP_ELICITATION_URL_MAX_LENGTH);
    assert!(parse_elicitation_url(&json!(expanded)).is_none());
}

// Review (MEDIUM): a collector the timeout abandons mid-dialog releases its `presented` binding, so the late
// "presented" mark of the dead dialog fires nothing.
#[tokio::test(start_paused = true)]
async fn an_abandoned_collector_releases_its_presented_binding() {
    use maho_ext_mcp::{
        form_types::mark_mcp_form_presented,
        modern::{
            elicitation::collect_mrtr_form,
            url_elicitation::{collect_url_consent, presentation_for_ui},
        },
    };
    let url = url::Url::parse("https://idp.example.test/authorize").unwrap();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(|_| Ok(()));
    let schema = bool_schema();
    let window = Duration::from_millis(50);
    for url_mode in [true, false] {
        let hanging = Arc::new(HangingSelectUi::default());
        let dialogs: Arc<dyn ExtensionUi> = hanging.clone();
        let fired = Arc::new(AtomicUsize::new(0));
        let count = fired.clone();
        let mut presentation = presentation_for_ui(&dialogs);
        presentation.presented = Some(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        let signal = AbortSignal::default();
        let abandoned = if url_mode {
            tokio::time::timeout(
                window,
                collect_url_consent(&presentation, "fx", "Sign in", &url, &signal, &open),
            )
            .await
            .is_err()
        } else {
            tokio::time::timeout(
                window,
                collect_mrtr_form(&presentation, "fx", "Ask", &schema, &signal),
            )
            .await
            .is_err()
        };
        assert!(
            abandoned,
            "the hanging dialog is abandoned by the timeout (url mode: {url_mode})"
        );
        let key = hanging
            .presented
            .lock()
            .unwrap()
            .clone()
            .expect("the dialog carried its presented key");
        mark_mcp_form_presented(Some(&key.0));
        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "the abandoned dialog's binding was released (url mode: {url_mode})"
        );
    }
}

// Review (MEDIUM): the timeout owns the signal the dialogs follow and aborts it before it abandons the collector, so a
// host dialog closes together with its consent instead of staying on screen.
#[tokio::test(start_paused = true)]
async fn the_timeout_aborts_the_signal_a_consent_dialog_follows() {
    let hanging = Arc::new(HangingSelectUi {
        honors_abort: true,
        ..Default::default()
    });
    let dialogs: Arc<dyn ExtensionUi> = hanging.clone();
    let open: maho_ext_mcp::auth::challenge_login::BrowserOpener = Arc::new(|_| Ok(()));
    let error = error_entries(&["https://idp.example.test/authorize"]);
    let answer = answer_url_elicitation_required(
        Some(&dialogs),
        &error,
        "fx",
        &open,
        Duration::from_millis(50),
    )
    .await
    .expect("the timeout cancels the consent");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("did not continue"), "{text}");
    assert!(
        hanging.saw_abort.load(Ordering::SeqCst),
        "the dialog saw its signal abort"
    );
}

#[tokio::test(start_paused = true)]
async fn the_timeout_aborts_the_signal_a_form_dialog_follows() {
    let hanging = Arc::new(HangingSelectUi {
        honors_abort: true,
        ..Default::default()
    });
    let dialogs: Arc<dyn ExtensionUi> = hanging.clone();
    assert_eq!(
        run_elicitation_form(&dialogs, "fx", "Ask", &schema(), Duration::from_millis(50))
            .await
            .unwrap(),
        cancel()
    );
    assert!(
        hanging.saw_abort.load(Ordering::SeqCst),
        "the dialog saw its signal abort"
    );
}

// Review HIGH: a `-32042` tool error on the real legacy dispatch is answered through the consenter the host UI's
// registration installs on the client: the consent dialog names the server and the URL, and the model gets retry
// guidance without the URL.
#[tokio::test]
async fn a_legacy_tool_error_32042_is_answered_through_the_real_dispatch() {
    use maho_ext_mcp::{
        config_schema::{McpServerConfig, Transport},
        log::McpLogger,
        request_origin::McpRequestOptions,
        tool_client::call_mcp_tool_request,
        transport::*,
    };
    let root = tempfile::tempdir().unwrap();
    let script = r#"const readline=require('node:readline'); const send=x=>process.stdout.write(JSON.stringify(x)+'\n'); readline.createInterface({input:process.stdin}).on('line',line=>{const x=JSON.parse(line); if(x.method==='server/discover'){send({jsonrpc:'2.0',id:x.id,error:{code:-32601,message:'Method not found'}});}else if(x.method==='initialize'){send({jsonrpc:'2.0',id:x.id,result:{protocolVersion:'2025-11-25',capabilities:{},serverInfo:{name:'fx',version:'1'}}});}else if(x.method==='tools/call'){send({jsonrpc:'2.0',id:x.id,error:{code:-32042,message:'URL elicitation required',data:{elicitations:[{mode:'url',message:'Sign in',url:'https://idp.example.test/authorize'}]}}});}});"#;
    let config = McpServerConfig {
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec!["-e".into(), script.into()]),
        ..Default::default()
    };
    let mut transport = create_mcp_transport(
        "fx",
        &config,
        None,
        Arc::new(Mutex::new(McpLogger::new("fx", root.path(), None).unwrap())),
    )
    .unwrap();
    // Only the host UI is wired: connecting installs the `-32042` consenter on the client.
    let dialogs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let shown = dialogs.clone();
    transport.elicitation_ui = Some(ui(default_input, move |title| {
        shown.lock().unwrap().push(title.to_owned());
        Some("Decline".into())
    }));
    let client = connect_mcp_transport(&transport).await.unwrap();
    let result = call_mcp_tool_request(
        &client,
        json!({"name": "fixture"}),
        None,
        Duration::from_secs(10),
        &McpRequestOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("did not continue"), "{text}");
    assert!(!text.contains("example.test"), "{text}");
    let titles = dialogs.lock().unwrap().clone();
    assert_eq!(titles.len(), 1, "{titles:?}");
    assert!(titles[0].contains("MCP server: fx"), "{titles:?}");
    assert!(
        titles[0].contains("https://idp.example.test/authorize"),
        "{titles:?}"
    );
    shutdown_mcp_transport(&transport).await.unwrap();
}
