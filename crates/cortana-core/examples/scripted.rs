use std::sync::Arc;

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, LlmRequest, LlmResponse, Message, Model, RunOptions,
    ToolCall, Usage, tool,
};
use serde::Deserialize;
use serde_json::json;

struct Scripted;

#[async_trait]
impl Model for Scripted {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let message = match request.messages.last() {
            Some(Message::User(_)) => {
                on_delta(Delta::Reasoning("Use the addition tool.".into()));
                AssistantMessage {
                    tool_calls: vec![ToolCall {
                        id: "add-1".into(),
                        name: "add".into(),
                        arguments: json!({"left": 18, "right": 24}),
                    }],
                    ..Default::default()
                }
            }
            Some(Message::Tool(result)) if !result.is_error => {
                let content = format!("The total is {}.", result.content);
                on_delta(Delta::Text(content.clone()));
                AssistantMessage {
                    content,
                    ..Default::default()
                }
            }
            _ => return Err("unexpected conversation for the scripted model".into()),
        };
        Ok(LlmResponse {
            message,
            usage: Usage {
                input_tokens: 12,
                output_tokens: 5,
            },
        })
    }
}

#[derive(Deserialize)]
struct Operands {
    left: i64,
    right: i64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), BoxError> {
    let add = tool(
        "add",
        "Add two integers",
        json!({
            "type": "object",
            "properties": {"left": {"type": "integer"}, "right": {"type": "integer"}},
            "required": ["left", "right"]
        }),
        |_ctx, args| async move {
            let operands: Operands = serde_json::from_value(args)?;
            let sum = operands
                .left
                .checked_add(operands.right)
                .ok_or("sum overflow")?;
            Ok(sum.to_string())
        },
    );
    let agent = Agent::builder(Arc::new(Scripted)).tool(add).build();
    let tape = agent.tape("example");
    let output = agent
        .run(
            &tape,
            "What is 18 + 24?",
            RunOptions {
                on_event: Some(&mut |event| println!("{event:?}")),
                ..Default::default()
            },
        )
        .await?;
    println!(
        "{} ({} steps, {:?})",
        output.text, output.steps, output.usage
    );
    Ok(())
}
