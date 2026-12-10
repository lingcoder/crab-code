pub mod client;
pub mod config;
pub mod discovery;
pub mod env_expansion;
pub mod health;
pub mod manager;
pub mod protocol;
pub mod server;
pub mod server_acl;
pub mod sse_server;
pub mod transport;

pub use client::McpClient;
pub use discovery::{McpServerConfig, McpTransportConfig, connect_server, parse_mcp_servers};
pub use health::{
    AutoReconnect, HealthChecker, HealthCheckerConfig, HealthStatus, Heartbeat, ReconnectConfig,
};
pub use manager::{DiscoveredPrompt, DiscoveredTool, McpManager, is_connection_error};
pub use protocol::{
    ClientCapabilities, ClientInfo, InitializeParams, InitializeResult, JsonRpcError,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpPrompt, McpResource, McpToolDef,
    PromptGetResult, PromptMessage, PromptMessageContent, ServerCapabilities, ServerInfo,
    ToolCallParams, ToolCallResult,
};
pub use server::{
    FileResourceHandler, McpServer, PromptHandler, ResourceHandler, SkillPromptHandler,
    ToolHandler, ToolRegistryHandler,
};
pub use sse_server::run_sse;
pub use transport::Transport;

pub use env_expansion::{expand_env_in_args, expand_env_vars};
pub use server_acl::{AclChannel, AclRules, ServerAclRegistry};
