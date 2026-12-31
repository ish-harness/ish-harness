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
        // System error 5 is "access denied" on Windows; on Unix it is an I/O error (`EIO`).
        _ if text.contains("ermission denied")
            || (cfg!(windows) && text.contains("os error 5)")) =>
        {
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
        let limits = self.command_defaults.limits();
        let done = self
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_error_5_is_access_denied_on_windows_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), "x").unwrap();
        let sandbox = LocalSandbox::new(root.path().to_str().unwrap());
        let text = std::io::Error::from_raw_os_error(5).to_string();
        let expected = if cfg!(windows) {
            FileError::PermissionDenied
        } else {
            FileError::Other(text.clone())
        };
        assert_eq!(file_error(&sandbox, "a", text), expected);
    }
}
