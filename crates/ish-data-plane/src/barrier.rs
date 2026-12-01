use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ArtifactBarrierConfig {
    pub enabled: bool,
    pub expected_artifacts: Vec<String>,
    pub max_retries: usize,
}

impl ArtifactBarrierConfig {
    pub fn new(expected: Vec<String>, max_retries: usize) -> Self {
        Self {
            enabled: true,
            expected_artifacts: expected,
            max_retries,
        }
    }

    /// Checks if all required artifacts are present on disk.
    /// Returns the list of missing file paths.
    pub fn find_missing(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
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
