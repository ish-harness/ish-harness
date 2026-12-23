//! A sandbox whose full tool outputs go to a temporary folder of the test's own, outside the
//! workspace, removed when the test ends (also when it panics).

use ish_caps::LocalSandbox;
use std::path::Path;

pub struct Sandbox {
    sandbox: LocalSandbox,
    /// Holds the output folder; dropped (and removed) with the sandbox.
    _outputs: tempfile::TempDir,
}

impl Sandbox {
    /// A sandbox of the workspace `dir`. The output folder itself does not exist yet: the
    /// sandbox makes it when it stores the first output.
    pub fn new(dir: &Path) -> Self {
        let outputs = tempfile::Builder::new()
            .prefix("ish-out-")
            .tempdir()
            .unwrap();
        Self {
            sandbox: LocalSandbox::new(dir.to_str().unwrap())
                .with_output_dir(outputs.path().join("outputs")),
            _outputs: outputs,
        }
    }

    pub fn with_isolated(self, isolated: bool) -> Self {
        self.map(|sandbox| sandbox.with_isolated(isolated))
    }

    /// The sandbox changed by `change`, keeping the same output folder.
    pub fn map(self, change: impl FnOnce(LocalSandbox) -> LocalSandbox) -> Self {
        Self {
            sandbox: change(self.sandbox),
            _outputs: self._outputs,
        }
    }
}

impl std::ops::Deref for Sandbox {
    type Target = LocalSandbox;

    fn deref(&self) -> &LocalSandbox {
        &self.sandbox
    }
}
