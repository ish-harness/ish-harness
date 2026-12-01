use ish_models::MockModel;

#[tokio::test]
async fn test_mock_model_creation() {
    let mock = MockModel::new(vec![]);
    let _ = mock;
}
