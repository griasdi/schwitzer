//! The MCP server: the omp plugin in shared repos lists, proposes, claims and finishes tasks of
//! the joined rooms through it, as this member.
//!
//! Streamable HTTP (rmcp 3.5) on `127.0.0.1` only. Every request needs the bearer token from
//! `<data dir>/mcp-token`; requests with an `Origin` header (browsers) are refused, and rmcp's
//! loopback Host allowlist stays on. None of this is configurable. Agents cannot accept,
//! reject, approve, replan or reopen: decisions come only through the tools whose description
//! starts "For the omp plugin, not for agents.", which the plugin never hands to its agent and
//! calls only from the human's own dialogs. Approving a plan is always allowed there; every
//! other decision needs the fast lane of the task or of its project ([`crate::lanes`]).

mod serve;
mod token;
mod tools;

pub use serve::{subscription, url};
pub use token::load_or_create_token;

/// Whether the server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpStatus {
    /// The server accepts connections on `url`.
    Listening { url: String },
    /// Another program holds the port; the server keeps trying and comes up when it is free.
    PortInUse,
    /// The listener could not start or stopped; holds the reason.
    Failed(String),
}

impl McpStatus {
    /// Why the server is down, for the pages that spell it out; `None` while it listens.
    /// `port` is the port the settings ask for.
    pub fn problem(&self, port: u16) -> Option<String> {
        match self {
            Self::Listening { .. } => None,
            Self::PortInUse => Some(format!("Port {port} is in use")),
            Self::Failed(reason) => Some(reason.clone()),
        }
    }
}

/// What the MCP server tells the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpEvent {
    Status(McpStatus),
    /// The plugin changed a fast lane; the app saves the settings.
    LanesChanged,
}
