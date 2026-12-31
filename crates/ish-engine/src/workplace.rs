//! What follows from an agent whose tools work in a sandbox apart from this machine. Everything that builds such an
//! agent goes through here, so none of it is forgotten in one place.

use crate::session::SessionFiles;
use crate::RunnerConfig;
use ish_caps::backend::SeparateSandbox;
use ish_data_plane::barrier::ArtifactFiles;
use std::sync::Arc;

/// Has an agent of `config` and `prompt` work in `sandbox`: the model is told where its tools work, and no file of the
/// agent is looked for on this machine. The answer is where a session of the agent finds its files.
pub fn work_apart(
    sandbox: &SeparateSandbox,
    config: &mut RunnerConfig,
    prompt: &mut String,
) -> SessionFiles {
    tell(sandbox, prompt);
    set_files(sandbox, config);
    config.files.clone()
}

/// The part of [`work_apart`] for the system text, once however often it is assembled.
pub fn tell(sandbox: &SeparateSandbox, prompt: &mut String) {
    let note = sandbox.prompt_note();
    if !prompt.contains(&note) {
        prompt.push_str(crate::presets::SYSTEM_PROMPT_SEPARATOR);
        prompt.push_str(&note);
    }
}

/// The part of [`work_apart`] for the run.
pub fn set_files(sandbox: &SeparateSandbox, config: &mut RunnerConfig) {
    config.files = SessionFiles::Sandbox(sandbox.clone());
    // The files a run has to write lie where its tools write them.
    if let Some(barrier) = config.artifact_barrier.as_mut() {
        barrier.files = ArtifactFiles::Elsewhere(Arc::new(sandbox.clone()));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::MockModel;
    use crate::Agent;
    use ish_caps::backend::{ContainerOptions, SeparateSandbox};
    use ish_data_plane::barrier::ArtifactBarrierConfig;

    /// A container that is never started: no engine is looked for until its first use.
    pub(crate) fn unstarted() -> SeparateSandbox {
        SeparateSandbox::in_container(ContainerOptions::new("img:1"), &[], None).unwrap()
    }

    #[test]
    fn an_agent_built_with_a_sandbox_apart_looks_for_nothing_here() {
        let config = RunnerConfig {
            artifact_barrier: Some(ArtifactBarrierConfig::new(vec!["report.md".into()], 0)),
            ..RunnerConfig::default()
        };
        let agent = Agent::builder(Arc::new(MockModel::new(Vec::new())))
            .sandbox(unstarted())
            .config(config)
            .build()
            .unwrap();
        assert!(agent.system_prompt().contains(&unstarted().prompt_note()));
        let config = &agent.runner().config;
        assert!(matches!(config.files, SessionFiles::Sandbox(_)));
        let barrier = config.artifact_barrier.as_ref().unwrap();
        assert!(matches!(barrier.files, ArtifactFiles::Elsewhere(_)));
    }

    #[test]
    fn a_second_sandbox_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let local = ish_caps::LocalSandbox::new(folder.path().to_str().unwrap());
        let agent = |first: ish_caps::Sandbox, second: ish_caps::Sandbox| {
            let model = Arc::new(MockModel::new(Vec::new()));
            Agent::builder(model).sandbox(first).sandbox(second).build()
        };
        for (first, second) in [
            (unstarted().into(), local.into()),
            (unstarted().into(), unstarted().into()),
        ] {
            let error = agent(first, second).err().expect("refused");
            assert!(error.contains("one sandbox"), "{error}");
        }
    }
}
