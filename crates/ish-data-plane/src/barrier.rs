use std::path::Path;
use std::sync::Arc;

/// Files that are not this machine's, among which the artifacts of an agent are looked for.
#[async_trait::async_trait]
pub trait ArtifactPlace: Send + Sync {
    /// Those of `paths` that are not there, or cannot be looked for.
    async fn missing(&self, paths: &[String]) -> Vec<String>;
}

/// Where the artifacts are looked for: where the agent's tools write them.
#[derive(Clone, Default)]
pub enum ArtifactFiles {
    #[default]
    Machine,
    Elsewhere(Arc<dyn ArtifactPlace>),
}

impl std::fmt::Debug for ArtifactFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ArtifactFiles::Machine => "Machine",
            ArtifactFiles::Elsewhere(_) => "Elsewhere",
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct ArtifactBarrierConfig {
    pub enabled: bool,
    pub expected_artifacts: Vec<String>,
    pub max_retries: usize,
    pub files: ArtifactFiles,
}

impl ArtifactBarrierConfig {
    pub fn new(expected: Vec<String>, max_retries: usize) -> Self {
        Self {
            enabled: true,
            expected_artifacts: expected,
            max_retries,
            files: ArtifactFiles::Machine,
        }
    }

    /// Checks if all required artifacts are present where the agent's tools write them.
    /// Returns the list of missing file paths.
    pub async fn find_missing(&self) -> Vec<String> {
        if !self.enabled || self.expected_artifacts.is_empty() {
            return Vec::new();
        }
        if let ArtifactFiles::Elsewhere(place) = &self.files {
            return place.missing(&self.expected_artifacts).await;
        }
        self.expected_artifacts
            .iter()
            .filter(|p| !Path::new(p).exists())
            .cloned()
            .collect()
    }

    pub fn format_barrier_prompt(missing: &[String]) -> String {
        let missing_formatted: Vec<String> = missing.iter().map(|m| format!("'{m}'")).collect();
        format!(
            "[System Checklist Barrier]: The task requires writing the following artifact(s) \
            before completion, but they are not yet present on disk: {}. \
            Please use your file-writing tools to create or finalize these files now.",
            missing_formatted.join(", ")
        )
    }
}
