use ish_data_plane::types::ChatMessage;
use ish_models::{MockModel, ModelBackend};

#[tokio::test]
async fn test_mock_model_creation() {
    let mock = MockModel::new(vec![]);
    let reply = mock.generate(&[ChatMessage::user("hi")]).await.unwrap();
    assert_eq!(reply.content.as_deref(), Some("Default mock response"));
    assert!(reply.tool_calls.is_empty());
}
