//! ACP agent mode — assemble the session from config like the other front
//! ends and serve `crab_acp::AcpServer` over stdio, keeping one
//! [`AgentRuntime`] per ACP session.

use std::collections::HashMap;
use std::sync::Arc;

use crab_acp::{AcpServer, AgentHandler, HandlerError, PromptTurn};
use crab_agents::{AgentRuntime, Frontend, PermissionWiring, SessionAssembly};
use tokio::sync::Mutex;

use crate::args::Cli;

type SharedRuntime = Arc<Mutex<AgentRuntime>>;
type Runtimes = Arc<Mutex<HashMap<String, SharedRuntime>>>;

/// Build the ACP agent from config and run it until stdin closes.
pub async fn run(cli: &Cli) -> anyhow::Result<()> {
    let options = crate::agent::bootstrap_options(cli, Frontend::Acp, None)?;
    let assembly = crab_agents::assemble(&options)?;
    let runtimes = Runtimes::default();
    let handler = CrabAgentHandler {
        assembly,
        runtimes: Arc::clone(&runtimes),
    };

    let served = AcpServer::new(handler).serve_stdio().await;
    for runtime in runtimes.lock().await.values() {
        runtime.lock().await.shutdown_teams().await;
    }
    served?;
    Ok(())
}

/// Engine glue passed to `crab-acp`: each ACP session gets its own runtime,
/// created on its first prompt, so conversation, cost and the budget carry
/// across that session's turns.
struct CrabAgentHandler {
    assembly: SessionAssembly,
    runtimes: Runtimes,
}

impl AgentHandler for CrabAgentHandler {
    async fn run_prompt(&self, turn: PromptTurn) -> Result<(), HandlerError> {
        let runtime = self.runtime(&turn.session_id).await;
        runtime
            .lock()
            .await
            .run_turn(&turn.prompt, turn.events, turn.cancel)
            .await?;
        Ok(())
    }
}

impl CrabAgentHandler {
    async fn runtime(&self, session_id: &str) -> SharedRuntime {
        let mut runtimes = self.runtimes.lock().await;
        if let Some(runtime) = runtimes.get(session_id) {
            return Arc::clone(runtime);
        }
        // ACP has no permission relay to the client yet; the editor is the
        // trust boundary, so tools run unattended.
        let mut init = self.assembly.runtime_config(PermissionWiring::Unattended);
        init.session_config.session_id = session_id.to_string();
        init.session_config.resume_session_id = None;
        let (runtime, _meta) = AgentRuntime::init(init).await;
        let runtime = Arc::new(Mutex::new(runtime));
        runtimes.insert(session_id.to_string(), Arc::clone(&runtime));
        runtime
    }
}
