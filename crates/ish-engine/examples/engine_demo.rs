use ish_engine::RunnerConfig;

fn main() {
    let config = RunnerConfig::default();
    println!("Agent runner configured for: {}", config.agent_name);
}
