//! cargo run -p remi-agentloop-core --example external_provider
use futures::{future::BoxFuture, stream, StreamExt};
use remi_agentloop_core::{prelude::*, tool::FunctionDefinition};
use serde_json::json;
use std::sync::Arc;

pub struct Calculator(pub &'static str);
impl ExternalToolProvider for Calculator {
    fn definitions(&self, _: &ToolDefinitionContext) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: self.0.into(),
                description: "Increment a number".into(),
                extra_prompt: None,
                parameters: json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
            },
        }]
    }
    fn execute(&self, request: ExternalToolRequest) -> BoxFuture<'_, ProviderResult> {
        Box::pin(async move {
            let value = request.call.arguments["value"]
                .as_i64()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| AgentError::tool(self.0, "expected incrementable integer"))?;
            Ok(ToolResult::Output(
                stream::iter([
                    ToolOutput::Delta("running".into()),
                    ToolOutput::text(value.to_string()),
                ])
                .boxed(),
            ))
        })
    }
}

#[allow(dead_code)]
fn main() -> Result<(), AgentError> {
    let provider: Arc<dyn ExternalToolProvider> = Arc::new(Calculator("increment"));
    let registry = ProviderToolRegistry::snapshot([provider], &Default::default())?;
    futures::executor::block_on(async {
        let call = ParsedToolCall {
            id: "1".into(),
            name: "increment".into(),
            arguments: json!({"value":41}),
        };
        if let ToolResult::Output(mut stream) =
            registry.invoke(call, None, &ChatCtx::default()).await?
        {
            while let Some(output) = stream.next().await {
                if let ToolOutput::Result(content) = output {
                    println!("{}", content.text_content());
                }
            }
        }
        Ok(())
    })
}
