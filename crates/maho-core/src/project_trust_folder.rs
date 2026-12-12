//! Port of senpi packages/coding-agent/src/core/project-trust-folder.ts, its trust-store side: what the store held for
//! the folder at the last look, and a "Do not trust" saved since then withdrawing the trust. Not ported: the implicit
//! trust that lapses once the folder holds content asking for a decision (`probe`), the in-process write log that
//! withdraws without a look, and the store revision that skips reading an unchanged store.

use crate::trust_manager::{ProjectTrustDecision, ProjectTrustStore, normalize_cwd};

/// The folder a session's settings manager decides trust for, with what the trust store held for it at the last look.
pub struct ProjectTrustFolder {
    /// The folder as the trust store keys it, fixed at open so a later read still matches the decision saved for it.
    key: String,
    store: ProjectTrustStore,
    /// The folder's nearest decision at the latest successful look (`Some(None)`: nothing saved). `None` until a look
    /// succeeds; the first one that does is the basis and withdraws nothing.
    last_look: Option<ProjectTrustDecision>,
}

impl ProjectTrustFolder {
    /// The folder as the session opens it: the store is read once, and that read is the basis a later "Do not trust"
    /// is compared with, so one already saved now (a trust given over it for the session) never withdraws the trust.
    /// A store that cannot be read leaves no basis.
    pub fn open(cwd: &str, agent_dir: &str) -> Self {
        let key = normalize_cwd(cwd);
        let store = ProjectTrustStore::new(agent_dir);
        let last_look = store.get(&key).ok();
        Self {
            key,
            store,
            last_look,
        }
    }

    /// Looks at the trust store again: true when the folder's nearest decision is a "Do not trust" that was not there
    /// at the last successful look, saved by this process or another one. A failed look is an error, so the gated
    /// action awaiting it refuses, and it keeps the last successful look: a "Do not trust" saved across the failure is
    /// still seen by the next look.
    pub fn refresh_store(&mut self) -> Result<bool, String> {
        let decision = self.store.get(&self.key)?;
        let withdrawn = decision == Some(false)
            && self
                .last_look
                .is_some_and(|previous| previous != Some(false));
        self.last_look = Some(decision);
        Ok(withdrawn)
    }
}
