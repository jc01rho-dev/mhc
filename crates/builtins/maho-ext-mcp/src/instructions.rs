/// Upstream `McpService#mcpInstructions` with the credential checks `getMcpInstructions` runs on read.
#[derive(Default)]
pub struct McpInstructionsCache {
    /// `None` until the first rebuild: a turn then waits for the lock, as upstream does.
    snapshot: Option<McpInstructionsSnapshot>,
    credentials: Vec<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
}
/// The blocks one rebuild kept: one service serves several sessions (senpi#8251), so each keeps its own.
#[derive(Clone, Default)]
pub struct McpInstructionsSnapshot {
    /// Upstream `setMcpInstructions(instructions)` without a session id.
    pub merged: String,
    /// Upstream `setMcpInstructions(instructions, sessionId)` per session.
    pub by_session: std::collections::BTreeMap<String, String>,
}
pub type McpInstructionsHandle = std::sync::Arc<std::sync::Mutex<McpInstructionsCache>>;
impl McpInstructionsCache {
    pub fn new(
        snapshot: McpInstructionsSnapshot,
        credentials: Vec<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        Self {
            snapshot: Some(snapshot),
            credentials,
        }
    }
    /// Upstream `getMcpInstructions`: the known block for `session_id`, or `None` before the first
    /// rebuild or when a connection's credentials went stale and the block must be rebuilt first.
    pub fn current(&self, session_id: Option<&str>) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        self.credentials
            .iter()
            .all(|current| current())
            .then(|| match session_id {
                Some(session_id) => snapshot
                    .by_session
                    .get(session_id)
                    .cloned()
                    .unwrap_or_default(),
                None => snapshot.merged.clone(),
            })
    }
}
/// Appends the block to the prompt unless it is empty or already there.
pub fn inject_mcp_instructions(instructions: &str, system_prompt: &str) -> Option<String> {
    if instructions.is_empty() || system_prompt.contains(instructions) {
        None
    } else {
        Some(format!("{system_prompt}\n\n{instructions}"))
    }
}
/// Rebuilds the instructions block `session_id`'s system prompt carries from the servers that session declares
/// (senpi#8251), so one session never sees a peer's server instructions. Without a session id, the merged view.
pub async fn refresh_mcp_instructions_for_session(
    service: &crate::service::McpService,
    session_id: Option<&str>,
) -> String {
    let block = build_mcp_instructions_block_for_session(service, session_id).await;
    service.set_mcp_instructions(block.clone(), session_id);
    block
}
/// Injects `session_id`'s block into the prompt, rebuilt on every turn: upstream caches it and rebuilds on a raced
/// connect, while this port reads the live connection state each turn, so a deferred connect, a reconnect, a
/// changed live value or a credential change reaches the next prompt without a separate invalidation path.
pub async fn inject_mcp_instructions_for_session(
    service: &crate::service::McpService,
    system_prompt: &str,
    session_id: Option<&str>,
) -> Option<String> {
    let block = refresh_mcp_instructions_for_session(service, session_id).await;
    inject_mcp_instructions(&block, system_prompt)
}
async fn build_mcp_instructions_block_for_session(
    service: &crate::service::McpService,
    session_id: Option<&str>,
) -> String {
    let mut instructions = Vec::new();
    // Upstream `getServerSnapshots(sessionId)` then `getConnection(snapshot.name)`/`getCachedInstructions`:
    // only the servers the session declares, and a stale-credential connection contributes nothing.
    let declared =
        session_id.map(|session_id| service.session_binding().declared_servers_for(session_id));
    for (name, connection) in service.connections.iter().filter(|(name, connection)| {
        declared
            .as_ref()
            .is_none_or(|declared| declared.contains(*name))
            && (connection.credentials_current)()
    }) {
        let entry = connection.entry.lock().await;
        let text =
            if entry.connection.state() == crate::connection::ServerConnectionState::Connected {
                match entry.connection.client() {
                    Ok(client) => client.instructions.read().await.clone(),
                    Err(_) => None,
                }
            } else {
                entry
                    .cached_catalog
                    .as_ref()
                    .and_then(|catalog| catalog.instructions.clone())
            };
        if let Some(text) = text {
            instructions.push((name.clone(), text));
        }
    }
    build_mcp_instructions_block(
        instructions
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    )
}
pub fn build_mcp_instructions_block<'a>(
    servers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    servers
        .into_iter()
        .filter(|(_, instructions)| !instructions.is_empty())
        .map(|(name, instructions)| {
            let capped = String::from_utf16_lossy(
                &instructions.encode_utf16().take(4000).collect::<Vec<_>>(),
            );
            format!(
                "<mcp_instructions server=\"{}\">\n{}\n</mcp_instructions>",
                escape_xml(name),
                escape_xml(&capped)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
