use std::sync::{Arc, Mutex};

use futures::stream;
use futures::{Stream, StreamExt};
use remi_agentloop_core::agent::{Agent, AgentExt};
use remi_agentloop_core::error::AgentError;
use remi_agentloop_core::state::{AgentState, StepConfig};
use remi_agentloop_core::tool::{
    registry::{DefaultToolRegistry, ToolRegistry},
    Tool, ToolOutput, ToolResult,
};
use remi_agentloop_core::types::{AgentEvent, ChatCtx, LoopInput, ParsedToolCall, ToolCallOutcome};
use serde_json::json;

#[derive(Clone, Default)]
struct RecordingInnerAgent {
    starts: Arc<Mutex<Vec<LoopInput>>>,
}

impl RecordingInnerAgent {
    fn starts(&self) -> Vec<LoopInput> {
        self.starts.lock().unwrap().clone()
    }
}

impl Agent for RecordingInnerAgent {
    type Request = LoopInput;
    type Response = AgentEvent;
    type Error = AgentError;

    async fn chat(
        &self,
        _ctx: ChatCtx,
        req: Self::Request,
    ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
        self.starts.lock().unwrap().push(req.clone());

        match req {
            LoopInput::Start { .. } => Ok(stream::iter(vec![AgentEvent::NeedToolExecution {
                state: AgentState::new(StepConfig::new("test-model")),
                tool_calls: vec![ParsedToolCall {
                    id: "call-1".to_string(),
                    name: "outer_add".to_string(),
                    arguments: json!({ "value": 41 }),
                }],
                completed_results: vec![],
            }])),
            LoopInput::Resume { results, .. } => {
                let rendered = match results.first() {
                    Some(ToolCallOutcome::Result { content, .. }) => content.text_content(),
                    Some(ToolCallOutcome::Error { error, .. }) => error.clone(),
                    None => String::new(),
                };
                Ok(stream::iter(vec![
                    AgentEvent::TextDelta(format!("resumed:{rendered}")),
                    AgentEvent::Done,
                ]))
            }
        }
    }
}

struct OuterAddTool;

impl Tool for OuterAddTool {
    fn name(&self) -> &str {
        "outer_add"
    }

    fn description(&self) -> &str {
        "Adds one to the provided value."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "value": { "type": "integer" }
            },
            "required": ["value"]
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _resume: Option<remi_agentloop_core::types::ResumePayload>,
        _ctx: ChatCtx,
    ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
        let value = arguments
            .get("value")
            .and_then(|value| value.as_i64())
            .unwrap_or_default();
        Ok(ToolResult::Output(stream::iter(vec![
            ToolOutput::Delta("running".to_string()),
            ToolOutput::text((value + 1).to_string()),
        ])))
    }
}

#[tokio::test]
async fn external_tool_layer_injects_executes_and_resumes() {
    let inner = RecordingInnerAgent::default();
    let agent = inner
        .clone()
        .layer(DefaultToolRegistry::new().tool(OuterAddTool).into_layer());

    let events = agent
        .chat(ChatCtx::default(), LoopInput::start("hello"))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;

    let starts = inner.starts();
    assert_eq!(starts.len(), 2);

    match &starts[0] {
        LoopInput::Start { extra_tools, .. } => {
            assert_eq!(extra_tools.len(), 1);
            assert_eq!(extra_tools[0].function.name, "outer_add");
        }
        other => panic!("expected start input, got {other:?}"),
    }

    match &starts[1] {
        LoopInput::Resume { results, .. } => {
            assert!(matches!(
                results.first(),
                Some(ToolCallOutcome::Result { tool_name, .. }) if tool_name == "outer_add"
            ));
        }
        other => panic!("expected resume input, got {other:?}"),
    }

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolDelta { id, delta, .. } if id == "call-1" && delta == "running"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult { id, result, .. } if id == "call-1" && result == "42"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta(text) if text == "resumed:42"
    )));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Done)));
}

#[path = "../examples/external_provider.rs"]
mod example;
use remi_agentloop_core::tool::provider::{ExternalToolProvider, ProviderToolRegistry};

#[tokio::test]
async fn provider_layer_streams_and_resumes_with_local_layer() {
    let provider: Arc<dyn ExternalToolProvider> = Arc::new(example::Calculator("outer_add"));
    let registry = ProviderToolRegistry::snapshot([provider], &Default::default()).unwrap();
    let inner = RecordingInnerAgent::default();
    let agent = inner
        .clone()
        .layer(DefaultToolRegistry::new().into_layer())
        .layer(registry.into_layer());
    let events = agent
        .chat(ChatCtx::default(), LoopInput::start("hello"))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(&inner.starts()[0], LoopInput::Start{extra_tools,..} if extra_tools.len()==1));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolDelta{id,..} if id=="call-1")));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::TextDelta(t) if t=="resumed:42")));
}

#[tokio::test]
async fn snapshot_routes_without_shadowing_and_leaves_unknown_calls_to_outer_layer() {
    let a: Arc<dyn ExternalToolProvider> = Arc::new(example::Calculator("a"));
    let b: Arc<dyn ExternalToolProvider> = Arc::new(example::Calculator("b"));
    assert!(ProviderToolRegistry::snapshot([a.clone(), a.clone()], &Default::default()).is_err());
    let registry = ProviderToolRegistry::snapshot([a, b], &Default::default()).unwrap();
    let calls = ["a", "b", "missing"].map(|name| ParsedToolCall {
        id: name.into(),
        name: name.into(),
        arguments: json!({"value":5}),
    });
    let results = registry
        .execute_parallel(&calls, &Default::default(), &ChatCtx::default())
        .await;
    assert!(results[0].1.is_ok() && results[1].1.is_ok());
    assert!(matches!(results[2].1, Err(AgentError::ToolNotFound(_))));
    let mut bad = calls[0].clone();
    bad.arguments = json!({});
    assert!(registry
        .invoke(bad, None, &ChatCtx::default())
        .await
        .is_err());
    let inner = RecordingInnerAgent::default();
    let agent = inner
        .layer(registry.into_layer())
        .layer(DefaultToolRegistry::new().tool(OuterAddTool).into_layer());
    let events = agent
        .chat(ChatCtx::default(), LoopInput::start("hello"))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(events
        .iter()
        .any(|e| matches!(e,AgentEvent::TextDelta(t) if t=="resumed:42")));
}

struct Interrupting;
impl ExternalToolProvider for Interrupting {
    fn definitions(
        &self,
        ctx: &remi_agentloop_core::tool::ToolDefinitionContext,
    ) -> Vec<remi_agentloop_core::tool::ToolDefinition> {
        example::Calculator("outer_add").definitions(ctx)
    }
    fn execute(
        &self,
        req: remi_agentloop_core::tool::provider::ExternalToolRequest,
    ) -> futures::future::BoxFuture<'_, remi_agentloop_core::tool::provider::ProviderResult> {
        Box::pin(async move {
            if req.context.is_cancelled() {
                return Err(AgentError::tool("outer_add", "parent cancelled"));
            }
            if let Some(resume) = req.resume {
                return Ok(ToolResult::Output(
                    stream::iter([ToolOutput::text(resume.result.to_string())]).boxed(),
                ));
            }
            Ok(ToolResult::Interrupt(
                remi_agentloop_core::tool::InterruptRequest::new("approval", json!(null)),
            ))
        })
    }
}

#[tokio::test]
async fn provider_preserves_resume_and_layer_cancellation_boundary() {
    use remi_agentloop_core::types::ResumePayload;
    let provider: Arc<dyn ExternalToolProvider> = Arc::new(Interrupting);
    let registry = ProviderToolRegistry::snapshot([provider], &Default::default()).unwrap();
    let call = ParsedToolCall {
        id: "c".into(),
        name: "outer_add".into(),
        arguments: json!({}),
    };
    let ctx = ChatCtx::default();
    let ToolResult::Interrupt(interrupt) = registry.invoke(call.clone(), None, &ctx).await.unwrap()
    else {
        panic!("missing interrupt")
    };
    let resumes = std::collections::HashMap::from([(
        "c".into(),
        ResumePayload {
            interrupt_id: interrupt.interrupt_id,
            result: json!(42),
        },
    )]);
    let (_, result) = registry
        .execute_parallel(&[call], &resumes, &ctx)
        .await
        .pop()
        .unwrap();
    let ToolResult::Output(mut output) = result.unwrap() else {
        panic!("missing result")
    };
    assert!(matches!(output.next().await,Some(ToolOutput::Result(c)) if c.text_content()=="42"));
    for (cancel, expected) in [
        (false, "layer-owned tool interrupts are not supported"),
        (true, "parent cancelled"),
    ] {
        let inner = RecordingInnerAgent::default();
        let agent = inner.layer(registry.clone().into_layer());
        let ctx = ChatCtx::default();
        if cancel {
            ctx.cancel();
        }
        let events = agent
            .chat(ctx, LoopInput::start("test"))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events
            .iter()
            .any(|e| matches!(e,AgentEvent::TextDelta(t) if t.contains(expected))));
    }
}
