use ish_testkit::echo_tool_schema;

#[test]
fn test_echo_tool_schema_structure() {
    let schema = echo_tool_schema();
    assert_eq!(schema["function"]["name"], "echo");
}
