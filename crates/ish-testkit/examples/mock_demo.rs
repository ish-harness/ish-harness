use ish_testkit::echo_tool_schema;

fn main() {
    let schema = echo_tool_schema();
    println!("Tool name: {}", schema["function"]["name"]);
}
