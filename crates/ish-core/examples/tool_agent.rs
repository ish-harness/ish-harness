use std::{env, io, sync::Arc};

use async_trait::async_trait;
use ish_core::{Agent, OpenAIModel};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};

struct LookupOrder;

#[async_trait]
impl ToolBackend for LookupOrder {
    fn name(&self) -> &str {
        "lookup_order"
    }

    fn description(&self) -> &str {
        "Look up the current status of an order."
    }

    fn schema_json(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": { "order_id": { "type": "string" } },
            "required": ["order_id"]
        }))
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let order_id = arguments["order_id"]
            .as_str()
            .ok_or_else(|| "order_id must be a string".to_string())?;
        Ok(format!("Order {order_id} is being prepared."))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = OpenAIModel::new(
        "gpt-4o-mini".into(),
        "https://api.openai.com/v1".into(),
        env::var("OPENAI_API_KEY")?,
        0.2,
    );
    let tools: Vec<Arc<dyn ToolBackend>> = vec![Arc::new(LookupOrder)];
    let agent = Agent::builder(Arc::new(model))
        .name("order_assistant")
        .instructions("Use the order lookup tool when relevant.")
        .tools(tools)
        .max_turns(8)
        .build()
        .map_err(io::Error::other)?;

    let result = agent
        .run("Where is order A-104?")
        .await
        .map_err(io::Error::other)?;
    println!("{}", result.content);
    Ok(())
}
