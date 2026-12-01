use ish_caps::wasm::WasmExecutionRequest;
use std::collections::BTreeMap;

fn main() {
    let req = WasmExecutionRequest {
        profile: Default::default(),
        module: vec![],
        stdin: vec![],
        args: vec![],
        env: BTreeMap::new(),
        fuel_limit: Some(500_000),
    };
    println!("WASM execution fuel limit: {:?}", req.fuel_limit);
}
