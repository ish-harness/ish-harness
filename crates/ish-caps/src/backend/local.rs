//! The folder of this machine as a backend. Its tools do not go through these operations: they work on the files
//! themselves, which is the faster form.

use super::{
    BackendCommand, BackendError, BackendOutput, FileError, Sandbox, SandboxBackend, Upload,
};
use crate::os_sandbox::LocalSandbox;
use async_trait::async_trait;

/// What went wrong with `path`, as a file error.
fn file_error(sandbox: &LocalSandbox, path: &str, text: String) -> FileError {
    let Ok(resolved) = sandbox.tool_path(path) else {
        return FileError::InvalidPath;
    };
    if resolved.is_dir() {
        return FileError::IsDirectory;
    }
    // Asked without opening it: opening a pipe waits for its other end.
    match std::fs::metadata(&resolved) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileError::NotFound,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => FileError::PermissionDenied,
        _ if text.contains("ermission denied") || text.contains("os error 5)") => {
            FileError::PermissionDenied
        }
        _ => FileError::Other(text),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, BackendError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| BackendError::Failed(format!("the file work did not end: {e}")))
}

#[async_trait]
impl SandboxBackend for LocalSandbox {
    async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError> {
        if !command.env.is_empty() {
            return Err(BackendError::Failed(
                "a folder of this machine takes no variables for one command".into(),
            ));
        }
        let folder = self.tool_path(&command.cwd).map_err(BackendError::Failed)?;
        let limits = self.command_defaults.limits();
        let done = self
            .rooted_at(folder)
            .execute_process_async(command.command, command.timeout, limits)
            .await
            .map_err(BackendError::Failed)?;
        if done.timed_out {
            return Err(BackendError::Failed(format!(
                "the command ran past its timeout of {} s",
                command.timeout.as_secs_f64()
            )));
        }
        Ok(BackendOutput {
            output: done.stdout + &done.stderr,
            exit_code: done.exit_code.unwrap_or(-1),
            truncated: false,
        })
    }

    async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        let sandbox = self.clone();
        blocking(move || {
            files
                .iter()
                .map(|file| {
                    sandbox
                        .write_bytes(&file.path, &file.content)
                        .map_err(
                            |text| match file_error(&sandbox, &file.path, text.clone()) {
                                // A file that is not there yet is no reason for a write to fail.
                                FileError::NotFound => FileError::Other(text),
                                error => error,
                            },
                        )
                })
                .collect()
        })
        .await
    }

    async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        let sandbox = self.clone();
        blocking(move || {
            paths
                .iter()
                .map(|path| {
                    sandbox
                        .read_bytes(path)
                        .map_err(|text| file_error(&sandbox, path, text))
                })
                .collect()
        })
        .await
    }
}

impl Sandbox {
    /// Writes files into the sandbox; one answer per file, in order.
    pub async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        match self {
            Sandbox::Local(sandbox) => SandboxBackend::upload_files(&**sandbox, files).await,
            Sandbox::Separate(sandbox) => sandbox.upload_files(files).await,
        }
    }

    /// Reads files out of the sandbox; one answer per path, in order.
    pub async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        match self {
            Sandbox::Local(sandbox) => SandboxBackend::download_files(&**sandbox, paths).await,
            Sandbox::Separate(sandbox) => sandbox.download_files(paths).await,
        }
    }
}
