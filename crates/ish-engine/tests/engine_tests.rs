#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_engine::RunnerConfig;

#[test]
fn test_runner_config_defaults() {
    let config = RunnerConfig::default();
    assert_eq!(config.agent_name, "agent");
    assert_eq!(config.max_turns, 20);
}
