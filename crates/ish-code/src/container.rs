//! `--sandbox container` and `container_network`: the commands and file tools of `ish code` run in a container that has
//! the project folder and nothing else of this machine.

use crate::cli::Options;
use crate::config::RunSettings;
use ish_caps::backend::{ContainerOptions, SeparateSandbox};
use ish_caps::confine::SandboxMode;
use std::path::{Path, PathBuf};

/// What a container is made of when nobody names an image: git, compilers and Python.
pub const DEFAULT_IMAGE: &str = "buildpack-deps:bookworm";

/// A container that was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub image: String,
    pub network: bool,
}

impl Wanted {
    /// The container `mode` asks for; `None`: it asks for none, and then an image is a mistake.
    pub fn of(mode: Option<SandboxMode>, image: Option<String>) -> Result<Option<Self>, String> {
        let network = match mode {
            Some(SandboxMode::Container) => false,
            Some(SandboxMode::ContainerNetwork) => true,
            _ if image.is_some() => {
                return Err(
                    "--sandbox-image / ISH_SANDBOX_IMAGE is the image of a container: it needs --sandbox container or \
                     container_network"
                        .into(),
                )
            }
            _ => return Ok(None),
        };
        let image = image.unwrap_or_else(|| DEFAULT_IMAGE.into());
        Ok(Some(Wanted { image, network }))
    }

    fn mode(&self) -> SandboxMode {
        match self.network {
            true => SandboxMode::ContainerNetwork,
            false => SandboxMode::Container,
        }
    }

    /// The line that says where the commands run.
    fn notice(&self) -> String {
        let network = if self.network { "with" } else { "without" };
        format!(
            "sandbox: {}: commands and file tools run in a container of {}, with the project folder and {network} network",
            self.mode().as_str(),
            self.image
        )
    }
}

/// The container an agent of `ish code` works in.
#[derive(Clone, Debug)]
pub struct Container {
    sandbox: SeparateSandbox,
    pub mode: SandboxMode,
    /// The line that says where the commands run.
    pub notice: String,
    /// The sessions of a host open and close it; else the agent does, for the one conversation it has.
    of_sessions: bool,
}

impl Container {
    /// The container the options ask for, for one conversation; `None` when they ask for none.
    pub fn of(options: &Options, settings: &RunSettings) -> Result<Option<Self>, String> {
        let wanted = settings.container.as_ref();
        wanted
            .map(|wanted| Self::made(wanted, &private(options, settings), false))
            .transpose()
    }

    /// The containers of the sessions a host serves.
    pub(crate) fn of_sessions(wanted: &Wanted, private: &[PathBuf]) -> Result<Self, String> {
        Self::made(wanted, private, true)
    }

    fn made(wanted: &Wanted, private: &[PathBuf], of_sessions: bool) -> Result<Self, String> {
        let mut options = ContainerOptions::new(wanted.image.clone());
        options.network = wanted.network;
        options.mount_workspace = true;
        Ok(Container {
            sandbox: SeparateSandbox::in_container(options, private, None)?,
            mode: wanted.mode(),
            notice: wanted.notice(),
            of_sessions,
        })
    }

    pub(crate) fn sandbox(&self) -> &SeparateSandbox {
        &self.sandbox
    }

    /// The one of a session that works in `folder`, named as the session names it.
    pub(crate) fn in_folder(&self, folder: &Path) -> Result<Self, String> {
        let mut container = self.clone();
        container.sandbox = {
            let inside = self.sandbox.inside(&folder.to_string_lossy())?;
            self.sandbox.clone().with_working_dir(&inside)?
        };
        Ok(container)
    }

    /// The sandbox of an agent that works in `workspace`.
    pub(crate) fn for_agent(&self, workspace: &Path) -> Result<SeparateSandbox, String> {
        let sandbox = self.sandbox.clone();
        if self.of_sessions {
            return Ok(sandbox);
        }
        let session = format!("ish-code-{}", crate::headless::unique_id());
        sandbox.of_session(&session, &[workspace.to_string_lossy().into_owned()])
    }
}

/// What a session or a server says as it starts: `notice`, where the commands run, and a line for each of `here`, what
/// stays on this machine.
pub(crate) fn start_lines(notice: String, here: Vec<String>) -> Vec<String> {
    let here = here.into_iter().map(|line| format!("sandbox: {line}"));
    std::iter::once(notice).chain(here).collect()
}

/// What `ish code` keeps for the user, which no container gets: the folders and files its options name, the ones of
/// its sessions and logins, and the outputs and job logs of every session.
pub(crate) fn private(options: &Options, settings: &RunSettings) -> Vec<PathBuf> {
    let mut private = crate::cli::own_folders(options, settings);
    let sessions = ish_engine::session::default_store_path();
    private.extend(sessions.parent().map(Path::to_path_buf));
    private.extend(["tool-output", "code-jobs"].map(ish_caps::user_temp_dir));
    private
}

#[cfg(test)]
mod tests {
    use crate::cli::parse_options_from;
    use crate::config::RunSettings;

    fn resolved(args: &[&str], variables: &[(&str, &str)]) -> Result<RunSettings, String> {
        let args = ["code"].iter().chain(args).map(|arg| arg.to_string());
        let options = parse_options_from(args)?;
        let env = |name: &str| {
            let found = variables.iter().find(|(variable, _)| *variable == name);
            found.map(|(_, value)| value.to_string())
        };
        RunSettings::resolve(&options.flags, &env, std::path::Path::new("/"), false)
    }

    #[test]
    fn the_image_goes_with_a_container_only() {
        let wanted = resolved(&["--sandbox", "container"], &[]).unwrap();
        let wanted = wanted.container.unwrap();
        assert_eq!(
            (wanted.image.as_str(), wanted.network),
            (super::DEFAULT_IMAGE, false)
        );
        let variables = [
            ("ISH_SANDBOX", "container_network"),
            ("ISH_SANDBOX_IMAGE", "node:22"),
        ];
        let wanted = resolved(&[], &variables).unwrap().container.unwrap();
        assert_eq!((wanted.image.as_str(), wanted.network), ("node:22", true));
        for args in [
            &["--sandbox-image", "node:22"][..],
            &["--sandbox-image", "node:22", "--sandbox", "workspace"],
        ] {
            let error = resolved(args, &[]).unwrap_err();
            assert!(error.contains("--sandbox container"), "{error}");
        }
        let error = resolved(&["--sandbox", "app"], &[]).unwrap_err();
        assert!(
            !error.contains("app,") && error.contains("container_network"),
            "{error}"
        );
    }
}
