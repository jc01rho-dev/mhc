use crate::{
    evaluate::{
        evaluate_external_spelling, evaluate_last_match, evaluate_opened, evaluate_patterns,
    },
    events::{PermissionEventEmitter, PermissionRepliedEvent},
    external_spellings::{Decision, decide_external_paths},
    path_facts::canonical_path,
    path_identity::{CanonicalPath, ExecutedPaths, RuleIdentities},
    types::{
        Action, ActivePermissionPreset, PermissionDecision, PermissionError, PermissionPresetLayer,
        PermissionPresetName, Reply, ReplyInput, Request, Rule, Ruleset,
    },
    walk_entry_policy::CanonicalIdentity,
    wildcard,
};
use std::{
    cell::{Cell, RefCell},
    fs,
    future::Future,
    path::Path,
};
use tokio::sync::oneshot;

/// How one request is decided (TS `DecisionOptions` plus the `ask` options that shape it).
#[derive(Clone, Debug, Default)]
pub struct DecisionOptions {
    /// Every lexical spelling of the target: for `external_directory` they restrict the resolved
    /// decision (most restrictive wins); for other permissions they replace the pattern.
    pub rule_aliases: Option<Vec<String>>,
    /// Raw inputs, for display only (senpi#4311); never widen a decision.
    pub original_paths: Option<Vec<String>>,
    /// The files the call opens, matched by identity against the path rules (senpi#4391).
    pub executed: Option<ExecutedPaths>,
    /// The tool asked for its `ask` to be approved (a tool-owned request's `autoApproveAsk`). Only an ask the user's
    /// own settings or CLI rules did not produce is approved; a user's explicit ask still prompts (senpi#6918).
    pub auto_approve_ask: bool,
    /// The `auto` preset is active, so preset and user rules combine by restrictiveness instead of last match.
    pub preset_bound: bool,
    /// The `auto` allowlist approved the call's target, so the preset's own blanket ask is approved.
    pub approve_blanket_ask: bool,
}
/// Options for [`PermissionService::ask_with`].
#[derive(Clone, Debug, Default)]
pub struct AskOptions {
    /// Only a deny decides; an ask is approved without prompting (unparsed-bash deny-only check).
    pub auto_approve_ask: bool,
    pub rule_aliases: Option<Vec<String>>,
    pub executed: Option<ExecutedPaths>,
    /// The `auto` preset is active: the same restrictiveness-combined decision a dispatch gets, so a request is
    /// not decided one way when dispatched and another when asked.
    pub preset_bound: bool,
    /// The `auto` allowlist approved this call's target, so the preset's own ask is approved without prompting.
    pub approve_blanket_ask: bool,
}

/// Whether full access answers a settings/CLI ask with allow (senpi#2465): only when the person chose it
/// (CLI, global settings or the default). A repository's own `.senpi/settings.json` naming it must not
/// silence the user's asks (senpi#6918), and an `auto`-bound call is decided by its preset.
pub fn full_access_answers_asks(
    preset: Option<PermissionPresetName>,
    layer: PermissionPresetLayer,
    options: &DecisionOptions,
) -> bool {
    // An allowlist of the layers a person chooses: any other value, a missing one included, fails closed.
    let user_chosen = matches!(
        layer,
        PermissionPresetLayer::Cli | PermissionPresetLayer::Global | PermissionPresetLayer::Default
    );
    !options.preset_bound && preset == Some(PermissionPresetName::FullAccess) && user_chosen
}

struct PendingEntry {
    info: Request,
    options: DecisionOptions,
    sender: oneshot::Sender<Result<(), PermissionError>>,
}
pub struct PermissionService {
    pending: Vec<PendingEntry>,
    approved: RefCell<Ruleset>,
    static_ruleset: Ruleset,
    agent_dir: Option<std::path::PathBuf>,
    project_dir: Option<std::path::PathBuf>,
    protected_store_path: Option<std::path::PathBuf>,
    approved_version: RefCell<Option<String>>,
    persisted_approved_count: Cell<usize>,
    emitter: PermissionEventEmitter,
    id_counter: u64,
    preset: Option<ActivePermissionPreset>,
    /// Frozen `open_session.context.approvals="refuse"` for this service (row 267, validated in
    /// `maho-rpc` and bound at `SessionStart` in `maho-ext-permission-system`): an `Ask` becomes
    /// `Deny`, while `Allow` and `Deny` stay unchanged so a refusing session can still run allowed tools.
    refuse_approvals: bool,
}
fn protected_store_deny(permission: &str) -> Decision {
    Decision {
        action: Action::Deny,
        rules: vec![Rule {
            preset: false,
            narrow_only: false,
            permission: permission.into(),
            pattern: "*".into(),
            action: Action::Deny,
        }],
    }
}
/// The last matching rule of `rules`, where `rules` may hold an untrusted project's narrow-only rules (senpi#8333).
/// A narrow-only rule counts only where it is at least as strict as `floor`, what the layers this slice does not hold
/// already decided for the target: it can never relax an earlier deny nor widen the fail-closed default. A rule the
/// person wrote (`!narrow_only`) decides exactly as it always did.
fn narrowed_last_match(
    permission: &str,
    targets: &[&str],
    rules: &[Rule],
    floor: Option<Action>,
    covers: Option<&dyn Fn(&Rule) -> bool>,
) -> Option<Rule> {
    crate::config::last_match_narrowed(rules, |rules| {
        evaluate_last_match(permission, targets, &[rules], None, covers)
            .and_then(|decided| rules.iter().rposition(|rule| *rule == decided))
    })
    .map(|index| rules[index].clone())
    .filter(|rule| {
        !rule.narrow_only
            || (rule.action != Action::Allow
                && floor.is_none_or(|floor| {
                    crate::config::restrictiveness(rule.action)
                        >= crate::config::restrictiveness(floor)
                }))
    })
}

fn target_is_protected_store(target: &str, store: &Path) -> bool {
    target_is_protected_store_with(target, store, crate::external_dir::network_root(target))
}
/// A network root is never canonicalized (that would contact the host). It is compared by text, and one
/// whose last component names the store's file counts as the store, since an administrative or loopback
/// share can reach the local store (senpi#6509).
fn target_is_protected_store_with(target: &str, store: &Path, network: bool) -> bool {
    if network {
        let store_text = store.to_string_lossy();
        let name = |spelling: &str| {
            spelling
                .split(['\\', '/'])
                .rfind(|part| !part.is_empty())
                .map(str::to_lowercase)
        };
        return target.to_lowercase() == store_text.to_lowercase()
            || name(target) == name(&store_text);
    }
    let target = Path::new(target);
    fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
        == fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf())
}
impl PermissionService {
    pub fn new(
        static_ruleset: Ruleset,
        approved: Ruleset,
        emitter: PermissionEventEmitter,
    ) -> Self {
        Self::with_preset(static_ruleset, approved, emitter, None)
    }
    pub fn with_preset(
        static_ruleset: Ruleset,
        approved: Ruleset,
        emitter: PermissionEventEmitter,
        preset: Option<ActivePermissionPreset>,
    ) -> Self {
        Self {
            pending: Vec::new(),
            persisted_approved_count: Cell::new(approved.len()),
            approved_version: RefCell::new(None),
            protected_store_path: None,
            agent_dir: None,
            project_dir: None,
            approved: RefCell::new(approved),
            static_ruleset,
            emitter,
            id_counter: 0,
            preset,
            refuse_approvals: false,
        }
    }
    /// Sets the frozen refuse-approvals flag bound from `open_session.context.approvals="refuse"`.
    pub fn set_refuse_approvals(&mut self, refuse: bool) {
        self.refuse_approvals = refuse;
    }
    pub fn refuses_approvals(&self) -> bool {
        self.refuse_approvals
    }
    /// The one decision for a pattern, used when it is asked and again whenever an "Always" reply
    /// re-checks the requests still pending (TS `dispatchDecision`). External paths are decided
    /// separately for the absolute lexical path, the physical-prefix spellings from the component
    /// walk and their proven on-disk case; the most restrictive decision wins (deny > ask > allow),
    /// and more than 16 spellings asks instead (senpi#4351). A path the walk cannot resolve is still
    /// decided by the rules on its own, so a name too long for any filesystem call cannot hide that
    /// another path hit a loop; there the rules can deny but not allow (senpi#6509). Remembered approvals match
    /// only the resolved target, so they cannot override a deny from any spelling.
    pub fn decide(&self, permission: &str, pattern: &str, options: &DecisionOptions) -> Decision {
        let decision = self.decide_inner(permission, pattern, options);
        // Row 267 preset semantics (synchronized with #384): in a refuse session only Ask is
        // converted to Deny; Allow stays usable and Deny stays Deny.
        if self.refuse_approvals && decision.action == Action::Ask {
            return Decision {
                action: Action::Deny,
                rules: decision.rules,
            };
        }
        decision
    }
    fn decide_inner(&self, permission: &str, pattern: &str, options: &DecisionOptions) -> Decision {
        self.refresh_approved();
        // A request that names no opened file (a tool's own parser) is still read in the folder of the session.
        let session_cwd = options
            .executed
            .as_ref()
            .map(|executed| executed.cwd.as_path())
            .or(self.project_dir.as_deref());
        crate::path_facts::decide_in(session_cwd, || {
            self.decide_rules(permission, pattern, options)
        })
    }
    fn decide_rules(&self, permission: &str, pattern: &str, options: &DecisionOptions) -> Decision {
        let aliases = options.rule_aliases.clone().unwrap_or_default();
        if permission == "external_directory" {
            let approved = self.approved.borrow().clone();
            let allows_every_path = self.allows_every_external_path(&approved, options);
            return decide_external_paths(
                &[pattern],
                &aliases,
                &mut |spelling: &str, resolved: &str, canonical_case: &dyn Fn(&str) -> String| {
                    self.decide_target(
                        permission,
                        &[spelling],
                        resolved,
                        (spelling != resolved).then_some(canonical_case),
                        options,
                    )
                },
                allows_every_path,
            );
        }
        let targets: Vec<&str> = if aliases.is_empty() {
            vec![pattern]
        } else {
            aliases.iter().map(String::as_str).collect()
        };
        options
            .executed
            .as_ref()
            .and_then(|executed| {
                self.decide_opened(permission, &targets, pattern, executed, options)
            })
            .unwrap_or_else(|| self.decide_target(permission, &targets, pattern, None, options))
    }
    /// The strictest decision over the files `pattern` opens, each matched by its spelling and by its identity
    /// (senpi#4391). `None` when no rule but `*` can apply or nothing is opened.
    fn decide_opened(
        &self,
        permission: &str,
        targets: &[&str],
        pattern: &str,
        executed: &ExecutedPaths,
        options: &DecisionOptions,
    ) -> Option<Decision> {
        let opened: Vec<&Path> = executed
            .opened
            .iter()
            .filter(|(written, _)| written == pattern)
            .map(|(_, opened)| opened.as_path())
            .collect();
        if opened.is_empty() {
            return None;
        }
        if self.protected_store_path.as_deref().is_some_and(|store| {
            opened
                .iter()
                .any(|opened| target_is_protected_store(&opened.to_string_lossy(), store))
        }) {
            return Some(protected_store_deny(permission));
        }
        let (mut path_rules, mut denies) = (false, false);
        for rule in self
            .static_ruleset
            .iter()
            .chain(self.approved.borrow().iter())
            .filter(|rule| wildcard::matches(permission, &rule.permission))
        {
            path_rules |= rule.pattern != "*";
            denies |= rule.action == Action::Deny;
        }
        if !path_rules {
            return None;
        }
        let identities = RuleIdentities::new(&executed.cwd, &executed.home);
        opened
            .into_iter()
            .map(|opened| {
                canonical_path(opened)
                    .ok()
                    .map(|target| {
                        self.decide_covered(
                            permission,
                            targets,
                            pattern,
                            None,
                            options,
                            Some(&|rule: &Rule| identities.covers(rule, &target)),
                        )
                    })
                    .filter(|_| !identities.unavailable())
                    .unwrap_or_else(|| {
                        self.decide_unresolved(permission, targets, pattern, denies, options)
                    })
            })
            .reduce(|strictest, next| {
                if crate::config::restrictiveness(next.action)
                    > crate::config::restrictiveness(strictest.action)
                {
                    next
                } else {
                    strictest
                }
            })
    }
    /// A path whose opened file is unknown is refused while a deny rule exists for the permission, since nothing shows
    /// that the rule does not mean it, and is never allowed without asking.
    /// SAFETY-DIVERGENCE(permission-system/identity-decision.ts): upstream lets an allow stand when no rule denies.
    fn decide_unresolved(
        &self,
        permission: &str,
        targets: &[&str],
        pattern: &str,
        denies: bool,
        options: &DecisionOptions,
    ) -> Decision {
        if denies {
            return Decision {
                action: Action::Deny,
                rules: vec![Rule {
                    preset: false,
                    narrow_only: false,
                    permission: permission.into(),
                    pattern: "(path could not be resolved)".into(),
                    action: Action::Deny,
                }],
            };
        }
        let mut decision = self.decide_covered(
            permission,
            targets,
            pattern,
            None,
            options,
            Some(&|_: &Rule| false),
        );
        if decision.action == Action::Allow {
            decision.action = Action::Ask;
        }
        decision
    }
    /// Last match wins over the static rules; a configured deny is final, otherwise a matching
    /// approval (allow or deny) decides. A spelling that differs from its resolved target keeps its lexical
    /// ancestry, so a resolved rule cannot erase a lexical symlink deny.
    fn decide_target(
        &self,
        permission: &str,
        targets: &[&str],
        approved_target: &str,
        ancestry: Option<&dyn Fn(&str) -> String>,
        options: &DecisionOptions,
    ) -> Decision {
        self.decide_covered(
            permission,
            targets,
            approved_target,
            ancestry,
            options,
            None,
        )
    }
    /// [`Self::decide_target`] for a call whose opened file is known: `covers` tells whether a rule governs that file.
    fn decide_covered(
        &self,
        permission: &str,
        targets: &[&str],
        approved_target: &str,
        ancestry: Option<&dyn Fn(&str) -> String>,
        options: &DecisionOptions,
        covers: Option<&dyn Fn(&Rule) -> bool>,
    ) -> Decision {
        if self.protected_store_path.as_deref().is_some_and(|store| {
            targets
                .iter()
                .any(|target| target_is_protected_store(target, store))
        }) {
            return protected_store_deny(permission);
        }
        let evaluate_target = |targets: &[&str], rules: &[Rule]| match covers {
            Some(covers) => evaluate_opened(permission, targets, rules, covers),
            None => evaluate_patterns(permission, targets, &[rules]),
        };
        let configured = match ancestry {
            Some(canonical_case) => {
                evaluate_external_spelling(targets, &self.static_ruleset, Some(canonical_case))
            }
            None => evaluate_target(targets, &self.static_ruleset),
        };
        // A configured deny on this spelling is final: an approval for the resolved target must not
        // override it (senpi#4351, HIGH 2), and a stricter later deny outranks a user's ask below.
        if configured.action == Action::Deny {
            return Decision {
                action: Action::Deny,
                rules: vec![configured],
            };
        }
        let approved_targets: Vec<&str> =
            if ancestry.is_some() || permission == "external_directory" {
                vec![approved_target]
            } else {
                targets.to_vec()
            };
        let remembered = {
            let approved = self.approved.borrow();
            let remembered = evaluate_target(&approved_targets, &approved);
            approved.contains(&remembered).then_some(remembered)
        };
        if let Some(remembered) = remembered {
            return Decision {
                action: remembered.action,
                rules: vec![remembered],
            };
        }
        // senpi#6918: with no preset bound, a user's own ask decides even when a later preset layer holds the
        // last match, so it always prompts and a tool's autoApproveAsk never approves it. The preset only fills
        // the gap the user left. A caller with no preset carries the project layer (fail closed), so a full-access
        // preset from a repository's own settings never collapses the user's asks.
        let preset_rules: Vec<Rule> = self
            .static_ruleset
            .iter()
            .filter(|rule| crate::config::is_preset_rule(rule))
            .cloned()
            .collect();
        let user_rules: Vec<Rule> = self
            .static_ruleset
            .iter()
            .filter(|rule| !crate::config::is_preset_rule(rule))
            .cloned()
            .collect();
        let preset_name = self.preset.map(|preset| preset.name);
        let preset_layer = self.preset_layer();
        let full_access = full_access_answers_asks(preset_name, preset_layer, options);
        if ancestry.is_some() {
            // The external-spelling path keeps its configured decision (must not erase lexical ancestry).
            let decided = Decision {
                action: configured.action,
                rules: vec![configured],
            };
            let approvable = decided.action == Action::Ask
                && options.auto_approve_ask
                && !user_rules.iter().any(|rule| rule == &decided.rules[0]);
            if (full_access && decided.action == Action::Ask) || approvable {
                Decision {
                    action: Action::Allow,
                    rules: decided.rules.clone(),
                }
            } else {
                decided
            }
        } else if options.preset_bound {
            let preset_rule =
                evaluate_last_match(permission, targets, &[&preset_rules], None, covers);
            // The slice is the person's layer alone, so the preset layer is its floor: a narrow-only project rule
            // may tighten what the preset decided, never loosen it.
            let floor = preset_rule.as_ref().map(|rule| rule.action);
            let user_rule = narrowed_last_match(permission, targets, &user_rules, floor, covers);
            let blanket = matches!(
                (
                    &preset_rule,
                    options.approve_blanket_ask || options.auto_approve_ask
                ),
                (Some(rule), true) if rule.action == Action::Ask
            );
            let preset_action = if blanket {
                Action::Allow
            } else {
                preset_rule.as_ref().map_or(Action::Ask, |rule| rule.action)
            };
            let user_action = user_rule.as_ref().map(|rule| rule.action);
            let restrictiveness = |action: Action| match action {
                Action::Deny => 2,
                Action::Ask => 1,
                Action::Allow => 0,
            };
            let combined = match user_action {
                None => preset_action,
                Some(user) if restrictiveness(preset_action) >= restrictiveness(user) => {
                    preset_action
                }
                Some(user) => user,
            };
            let rules = match (preset_rule, user_rule) {
                (Some(preset_decided), Some(user_decided)) => {
                    if restrictiveness(preset_action) >= restrictiveness(combined)
                        && combined == preset_action
                    {
                        vec![preset_decided]
                    } else {
                        vec![user_decided]
                    }
                }
                (Some(preset_decided), None) => vec![preset_decided],
                (None, Some(user_decided)) => vec![user_decided],
                (None, None) => vec![Rule {
                    preset: false,
                    narrow_only: false,
                    permission: permission.into(),
                    pattern: "*".into(),
                    action: Action::Ask,
                }],
            };
            Decision {
                action: combined,
                rules,
            }
        } else {
            // Every static rule, the preset layer and the project's own narrowing included, already reached this
            // `configured` decision (and a configured `Deny` returned above), so the slice needs no floor of its own.
            let user_rule = narrowed_last_match(permission, targets, &user_rules, None, covers);
            let user_ask = matches!(&user_rule, Some(rule) if rule.action == Action::Ask);
            let decided_action = if user_ask {
                Action::Ask
            } else {
                configured.action
            };
            let decided_rule = if user_ask {
                user_rule.unwrap_or(configured.clone())
            } else {
                configured.clone()
            };
            let approvable = decided_action == Action::Ask && options.auto_approve_ask && !user_ask;
            let action = if (full_access && decided_action == Action::Ask) || approvable {
                Action::Allow
            } else {
                decided_action
            };
            Decision {
                action,
                rules: vec![decided_rule],
            }
        }
    }
    /// No preset: nothing collapses, and the layer is the most restrictive one (senpi#6918).
    fn preset_layer(&self) -> PermissionPresetLayer {
        self.preset
            .map_or(PermissionPresetLayer::Project, |preset| preset.layer)
    }
    /// Whether any external path at all is allowed. Where full access answers the asks, only a deny could decide
    /// otherwise. Elsewhere every rule that covers `external_directory` has to allow, and one of them has to
    /// cover every path, since a path no rule matches is asked for (senpi#6825).
    fn allows_every_external_path(&self, approved: &Ruleset, options: &DecisionOptions) -> bool {
        let rules: Vec<&Rule> = self
            .static_ruleset
            .iter()
            .chain(approved.iter())
            .filter(|rule| wildcard::matches("external_directory", &rule.permission))
            .collect();
        if full_access_answers_asks(
            self.preset.map(|preset| preset.name),
            self.preset_layer(),
            options,
        ) {
            return rules.iter().all(|rule| rule.action != Action::Deny);
        }
        rules.iter().all(|rule| rule.action == Action::Allow)
            && rules.iter().any(|rule| rule.pattern == "*")
    }
    /// Whether any rule this service decides with (settings, CLI, persisted and this run's answers)
    /// could deny one of `permissions`: a walk with none skips the per-entry check (senpi#7687).
    pub fn has_deny_rule(&self, permissions: &[&str]) -> bool {
        self.refresh_approved();
        let approved = self.approved.borrow();
        self.static_ruleset
            .iter()
            .chain(approved.iter())
            .any(|rule| {
                rule.action == Action::Deny
                    && permissions
                        .iter()
                        .any(|permission| wildcard::matches(permission, &rule.permission))
            })
    }
    /// The decision a direct call on a walked entry gets (TS `dispatchDecision` with
    /// `identity.canonical`, senpi#7687): every spelling in `spellings` (the first is the entry as
    /// walked) and the canonical identity are rule aliases of one target, and `opened`, the walk's rules
    /// and the file the entry leads to, lets a rule decide that file in any spelling. On a case-folding
    /// volume a configured rule spelled in another case than the entry on disk also decides, since the
    /// volume opens the same entry under either case.
    pub fn decide_walked(
        &self,
        permission: &str,
        spellings: &[String],
        canonical: Option<&CanonicalIdentity>,
        opened: Option<(&RuleIdentities, &CanonicalPath)>,
    ) -> Action {
        let Some(walked) = spellings.first() else {
            return Action::Ask;
        };
        let mut aliases = spellings.to_vec();
        if let Some(canonical) = canonical
            && !aliases.contains(&canonical.path)
        {
            aliases.push(canonical.path.clone());
        }
        let options = DecisionOptions {
            rule_aliases: Some(aliases.clone()),
            original_paths: None,
            ..Default::default()
        };
        let action = match opened {
            Some((rules, target)) => {
                self.refresh_approved();
                let targets: Vec<&str> = aliases.iter().map(String::as_str).collect();
                let decided = self.decide_covered(
                    permission,
                    &targets,
                    walked,
                    None,
                    &options,
                    Some(&|rule: &Rule| rules.covers(rule, target)),
                );
                // A rule the worker did not answer for may be the deny.
                if rules.unavailable() || (self.refuse_approvals && decided.action == Action::Ask) {
                    Action::Deny
                } else {
                    decided.action
                }
            }
            None => self.decide(permission, walked, &options).action,
        };
        // The refuse conversion (Ask -> Deny) is already applied; a walked Ask in a refuse
        // session therefore arrives here as Deny and is excluded, exactly like a direct call.
        // Only `Action::Deny` returns early so an `Allow` rule still reaches the case-folded deny
        // check below even when `refuse_approvals` is set.
        if action == Action::Deny {
            return action;
        }
        if !canonical.is_some_and(|canonical| canonical.folds_case) {
            return action;
        }
        let folded: Ruleset = self
            .static_ruleset
            .iter()
            .map(|rule| Rule {
                preset: rule.preset,
                narrow_only: rule.narrow_only,
                permission: rule.permission.clone(),
                pattern: rule.pattern.to_lowercase(),
                action: rule.action,
            })
            .collect();
        let targets: Vec<String> = aliases.iter().map(|alias| alias.to_lowercase()).collect();
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        // A configured deny is final, as in `decide_target`; the folded view only adds denials.
        if evaluate_patterns(permission, &targets, &[folded.as_slice()]).action == Action::Deny {
            return Action::Deny;
        }
        action
    }
    pub fn ask(
        &mut self,
        info: Request,
    ) -> impl Future<Output = Result<(), PermissionError>> + use<> {
        self.ask_with(info, AskOptions::default())
    }
    /// Request permission for a tool call. Resolves if allowed, errors on denial.
    pub fn ask_with(
        &mut self,
        info: Request,
        ask: AskOptions,
    ) -> impl Future<Output = Result<(), PermissionError>> + use<> {
        let mut info = info;
        if info.id.is_empty() {
            self.id_counter += 1;
            info.id = format!("permission-{}", self.id_counter);
        }
        let options = DecisionOptions {
            rule_aliases: ask.rule_aliases,
            original_paths: info.original_paths.clone(),
            executed: ask.executed,
            auto_approve_ask: ask.auto_approve_ask,
            preset_bound: ask.preset_bound,
            approve_blanket_ask: ask.approve_blanket_ask,
        };
        let mut denied = Vec::new();
        let mut needs_ask = false;
        for pattern in &info.patterns {
            match self.decide(&info.permission, pattern, &options).action {
                Action::Deny => denied.push(pattern.clone()),
                Action::Ask => needs_ask = true,
                Action::Allow => {}
            }
        }
        let (sender, receiver) = oneshot::channel();
        if !denied.is_empty() {
            if sender.send(Err(PermissionError::Denied(denied))).is_err() {
                unreachable!("receiver exists");
            }
        } else if !needs_ask {
            self.emit_replied(&info, PermissionDecision::Allow);
            if sender.send(Ok(())).is_err() {
                unreachable!("receiver exists");
            }
        } else {
            self.pending.push(PendingEntry {
                info: info.clone(),
                options,
                sender,
            });
            if let Err(error) = self.emitter.emit_asked(&info) {
                maho_ext_api::diagnostic(&format!("Error in permission_asked handler: {error}"));
            }
        }
        async move { receiver.await.unwrap_or(Err(PermissionError::Rejected)) }
    }
    fn emit_replied(&self, info: &Request, reply: PermissionDecision) {
        if let Err(error) = self.emitter.emit_replied(PermissionRepliedEvent {
            request_id: info.id.clone(),
            session_id: info.session_id.clone(),
            reply,
        }) {
            maho_ext_api::diagnostic(&format!("Error in permission_replied handler: {error}"));
        }
    }
    /// Ends one pending request whose call was stopped. Nobody answered, so the other requests of the
    /// session stay (senpi#9963).
    pub fn withdraw(&mut self, request_id: &str) {
        let Some(index) = self
            .pending
            .iter()
            .position(|entry| entry.info.id == request_id)
        else {
            return;
        };
        let entry = self.pending.remove(index);
        self.emit_replied(&entry.info, PermissionDecision::Reject);
        if entry.sender.send(Err(PermissionError::Rejected)).is_err() {
            maho_ext_api::diagnostic("Permission requester dropped before rejection");
        }
    }
    /// Applies a reply to the matching pending request and returns the rules an accepted "Always"
    /// added to the session; a reply for a request that was already settled adds nothing.
    pub fn reply(&mut self, input: ReplyInput) -> Ruleset {
        let Some(index) = self
            .pending
            .iter()
            .position(|entry| entry.info.id == input.request_id)
        else {
            return Vec::new();
        };
        let entry = self.pending.remove(index);
        let decision = match input.reply {
            Reply::Once => PermissionDecision::Once,
            Reply::Always => PermissionDecision::Always,
            Reply::Reject => PermissionDecision::Reject,
        };
        self.emit_replied(&entry.info, decision);
        match input.reply {
            Reply::Reject => {
                let error = if let Some(refusal) = input.refusal {
                    PermissionError::Refused(refusal)
                } else {
                    match input.message.filter(|message| !message.is_empty()) {
                        Some(message) => PermissionError::Corrected(message),
                        None => PermissionError::Rejected,
                    }
                };
                if entry.sender.send(Err(error)).is_err() {
                    maho_ext_api::diagnostic("Permission requester dropped before rejection");
                }
                let mut index = 0;
                while index < self.pending.len() {
                    if self.pending[index].info.session_id == entry.info.session_id {
                        let other = self.pending.remove(index);
                        self.emit_replied(&other.info, PermissionDecision::Reject);
                        if other.sender.send(Err(PermissionError::Rejected)).is_err() {
                            maho_ext_api::diagnostic(
                                "Permission requester dropped before rejection",
                            );
                        }
                    } else {
                        index += 1;
                    }
                }
                Vec::new()
            }
            Reply::Once => {
                if entry.sender.send(Ok(())).is_err() {
                    maho_ext_api::diagnostic("Permission requester dropped before approval");
                }
                Vec::new()
            }
            Reply::Always => {
                let mut accepted = Vec::new();
                for pattern in input.always.as_ref().unwrap_or(&entry.info.always) {
                    let rule = Rule {
                        preset: false,
                        narrow_only: false,
                        permission: entry.info.permission.clone(),
                        pattern: pattern.clone(),
                        action: Action::Allow,
                    };
                    self.approved.borrow_mut().push(rule.clone());
                    accepted.push(rule);
                }
                if entry.sender.send(Ok(())).is_err() {
                    maho_ext_api::diagnostic("Permission requester dropped before approval");
                }
                let mut index = 0;
                while index < self.pending.len() {
                    let other = &self.pending[index];
                    if other.info.session_id == entry.info.session_id
                        && other.info.patterns.iter().all(|pattern| {
                            self.decide(&other.info.permission, pattern, &other.options)
                                .action
                                == Action::Allow
                        })
                    {
                        let other = self.pending.remove(index);
                        self.emit_replied(&other.info, PermissionDecision::Always);
                        if other.sender.send(Ok(())).is_err() {
                            maho_ext_api::diagnostic(
                                "Permission requester dropped before approval",
                            );
                        }
                    } else {
                        index += 1;
                    }
                }
                accepted
            }
        }
    }
    pub fn list(&self) -> Vec<Request> {
        self.pending
            .iter()
            .map(|entry| entry.info.clone())
            .collect()
    }
    pub fn with_store_paths(
        self,
        agent_dir: &std::path::Path,
        project_dir: &std::path::Path,
    ) -> Self {
        let approved_version = crate::storage::approved_file_version(agent_dir, project_dir);
        self.with_store_paths_loaded_at(agent_dir, project_dir, approved_version)
    }
    /// Binds the store paths with the version the caller read before it loaded `approved`, so a
    /// rule removed while the session starts is seen on the first decision (senpi#8870).
    pub fn with_store_paths_loaded_at(
        mut self,
        agent_dir: &std::path::Path,
        project_dir: &std::path::Path,
        approved_version: Option<String>,
    ) -> Self {
        self.agent_dir = Some(agent_dir.to_path_buf());
        self.project_dir = Some(project_dir.to_path_buf());
        self.protected_store_path = Some(crate::storage::approved_store_real_path(
            agent_dir,
            project_dir,
        ));
        *self.approved_version.borrow_mut() = approved_version;
        self
    }
    fn refresh_approved(&self) {
        let (Some(agent_dir), Some(project_dir)) = (&self.agent_dir, &self.project_dir) else {
            return;
        };
        let version = crate::storage::approved_file_version(agent_dir, project_dir);
        if version == *self.approved_version.borrow() {
            return;
        }
        let fresh = crate::storage::load_approved(agent_dir, project_dir);
        let persisted = self.persisted_approved_count.get();
        let current = self.approved.borrow();
        let local = current.get(persisted..).unwrap_or_default().to_vec();
        drop(current);
        let updated = [fresh.clone(), local].concat();
        *self.approved.borrow_mut() = updated;
        self.persisted_approved_count.set(fresh.len());
        *self.approved_version.borrow_mut() = version;
    }
    pub fn get_approved(&self) -> Ruleset {
        self.approved.borrow().clone()
    }
    /// This run's answers the store has not taken yet (senpi `getSessionApproved`): a reload carries
    /// them over and the shutdown append retries them.
    pub fn session_approved(&self) -> Ruleset {
        let current = self.approved.borrow();
        current
            .get(self.persisted_approved_count.get()..)
            .unwrap_or_default()
            .to_vec()
    }
    /// These answers are in the project's store now, which every decision re-reads. Their copies here
    /// go, so that a rule a person removes from the store asks again in the session that gave the
    /// answer, too (senpi#8870).
    pub fn answers_stored(&mut self, rules: &[Rule]) {
        if rules.is_empty() {
            return;
        }
        let persisted = self.persisted_approved_count.get();
        let mut current = self.approved.borrow_mut();
        let mut local = current.get(persisted..).unwrap_or_default().to_vec();
        local.retain(|rule| {
            !rules.iter().any(|stored| {
                stored.permission == rule.permission && stored.pattern == rule.pattern
            })
        });
        current.truncate(persisted);
        current.extend(local);
    }
    /// Takes over the answers the service before this one still holds for the same store; a
    /// re-read of the store leaves them alone and a rule the store already holds is not copied
    /// twice (senpi#8870).
    pub fn carry_answers(&mut self, previous: &PermissionService) {
        if previous.agent_dir != self.agent_dir || previous.project_dir != self.project_dir {
            return;
        }
        // Answers stay local until SessionShutdown writes them, so every rule past the persisted
        // count is one this store has not taken.
        let current = previous.approved.borrow();
        let local = current
            .get(previous.persisted_approved_count.get()..)
            .unwrap_or_default()
            .to_vec();
        drop(current);
        let mut own = self.approved.borrow_mut();
        for rule in local {
            if !own.contains(&rule) {
                own.push(rule);
            }
        }
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
