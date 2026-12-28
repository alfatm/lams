//! The door for agents: the Model Context Protocol, over the standard streams or behind `serve`.

use std::sync::Arc;

use axum::http::request::Parts;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::Value;

use crate::tools::{INSTRUCTIONS, Tools, envelope, list};
use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct Server {
    /// Without them every request brings its own: over HTTP each is signed in by itself.
    tools: Option<Arc<Tools>>,
}

impl Server {
    pub fn new(tools: Option<Arc<Tools>>) -> Self {
        Self { tools }
    }

    /// Until the client closes its end.
    pub async fn serve_stdio(self) -> Result<()> {
        let failed = |error: String| Error::invalid("mcp", error);
        let service = self.serve(rmcp::transport::stdio()).await.map_err(|error| failed(error.to_string()))?;
        service.waiting().await.map_err(|error| failed(error.to_string()))?;
        Ok(())
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("lams", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(list()))
    }

    /// A refusal is an answer for the agent to read, not a failure of the protocol.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let brought = || context.extensions.get::<Parts>()?.extensions.get::<Arc<Tools>>().cloned();
        let tools = self.tools.clone().or_else(brought);
        let tools = tools.ok_or_else(|| ErrorData::internal_error("the request is not signed in", None))?;
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let result = tools.call(&request.name, arguments).await;
        let text = vec![ContentBlock::text(envelope(&result).to_string())];
        Ok(if result.is_ok() { CallToolResult::success(text) } else { CallToolResult::error(text) }.into())
    }
}
