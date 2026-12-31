//! An event that cannot be decoded fails the pull that took it, once: the next pull goes on behind it.

use crate::runtime::Pulls;
use crate::types::{ModelResponse, StreamEvent};
use crate::{Agent, ModelChunks};

fn agent() -> Agent {
    Agent::new().model_handler(|_, chunks: ModelChunks| {
        chunks.send("a")?;
        chunks.send("b")?;
        Ok(ModelResponse::new().content("ab"))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_that_cannot_be_decoded_fails_its_pull_only() {
    let expected: Vec<String> = agent()
        .stream("x")
        .unwrap()
        .map(|event| event.unwrap().event_type.to_string())
        .collect();
    let stream = agent().stream("x").unwrap();
    let (id, pulls) = (
        stream.native_handle().unwrap(),
        Pulls::new("agent.stream.advance"),
    );
    // a stream of numbers has no such event
    assert!(tokio::task::block_in_place(|| pulls.next::<u64>(&id, None)).is_err());
    let second = tokio::task::block_in_place(|| pulls.next::<StreamEvent>(&id, None));
    assert_eq!(second.unwrap().unwrap().event_type.to_string(), expected[1]);
    assert!(pulls.next_async::<u64>(id.clone(), None).await.is_err());
    let fourth = pulls.next_async::<StreamEvent>(id, None).await;
    assert_eq!(fourth.unwrap().unwrap().event_type.to_string(), expected[3]);
    stream.close().unwrap();
}
