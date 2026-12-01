use ish_caps::wasm::WasmExecutionRequest;
use std::collections::BTreeMap;

#[test]
fn test_wasm_execution_request() {
    let request = WasmExecutionRequest {
        profile: Default::default(),
        module: vec![],
        stdin: vec![],
        args: vec![],
        env: BTreeMap::new(),
        fuel_limit: Some(1_000_000),
    };
    assert_eq!(request.fuel_limit, Some(1_000_000));
}
