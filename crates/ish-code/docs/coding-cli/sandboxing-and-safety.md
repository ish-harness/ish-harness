---
id: sandboxing-and-safety
title: Sandboxing and Permissions
slug: /coding-cli/sandboxing-and-safety
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Sandboxing and Permissions

Coding agents can apply file-operation rules and mask values that the
application has registered. For commands that run on this machine, an OS sandbox
limits the commands themselves, on Linux and macOS.

## Command sandbox

`--sandbox` (or `ISH_SANDBOX`) says what the operating system of this machine lets `bash` and everything it starts do:

| Value | Files | Network |
| --- | --- | --- |
| `workspace` | written only in the workspace and a temporary folder of the command's own (`$TMPDIR`) | none, `localhost` included |
| `workspace_network` | the same | TCP and UDP |
| `container`, `container_network` | in a container that has the workspace and nothing else of this machine ([below](#commands-in-a-container)) | none; that of the container engine |
| `off` | whatever your user may do | whatever your user may do |

The sandbox limits what commands can do by accident or by simple means. It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code.

`ish code`, `serve-acp` and `serve-mcp` start with `workspace` and say so in one line on standard error; `run` and
`eval` start with `off`. To install packages or reach a local server, start with `--sandbox workspace_network`; to switch
the sandbox off, use `--sandbox off`. `--isolated` does not switch it off. After a command that failed, the model reads
one line that says what held it and which option changes that.

- **Linux** (5.19 and later, x86_64 and aarch64): Landlock and seccomp; no program has to be installed. **macOS**:
  Seatbelt, through `sandbox-exec`, which Apple marks as deprecated and has not replaced.
- **Windows**, a Linux kernel without Landlock, and Linux 5.13 to 5.18, whose Landlock refuses every rename between two
  folders: there is no sandbox. The session runs without one and prints a warning that begins `sandbox: not_enforced`.
- MCP servers and hooks are not confined, so the sandbox looks at what they are started from (below).

### Files beside your keys on Linux

Landlock can only allow. To keep your keys and ish's own files from being read, the sandbox allows each entry beside
them one by one, in their folder and in every folder above it (your home folder among them), anew for each command.
A rule holds for the file that was there, so a command that already runs, such as a background job, cannot read a file
there that was since replaced by renaming another over it, as editors and `git config --global` do, or one made there
since it started. The next command can. Folders with many entries on the way to these files make each command start
more slowly.

### Linux without a mount namespace

Many Linux systems, Ubuntu among them, do not let a program make a mount namespace without privileges. The sandbox then
still keeps commands from writing outside the workspace, but not from single files in it. The line at the start, `/status`
and the notice an ACP client gets then say so, naming what is open in this session:

> this Linux gives commands no mount namespace, so in the workspace folders they can also change git's settings and hooks,
> ish's settings and the programs its hooks run, ish's own files such as its database (and read them), your keys and
> logins (and read them); to prevent it, allow unprivileged user namespaces (on Ubuntu: `sudo sysctl
> kernel.apparmor_restrict_unprivileged_userns=0`)

The setting holds for every program on the machine, until the next start. Over HTTP and in the SDKs, `limits` of
`sandbox_state` and `session.info` holds `file_metadata_writable` on Linux exactly when there is no mount namespace.

### Commands in a container

```bash
ish code --sandbox container
ish code --sandbox container --sandbox-image node:22
ish code run "fix the failing test" --sandbox container_network
```

`bash`, `read`, `write`, `edit`, `grep` and `glob` run in a container of the installed `docker`, or else `podman`. The
workspace is mounted writable at its own path (on Windows as `/c/...`) and is the only folder of this machine the
container has. `ish code` itself, the model calls and your keys stay outside. `--sandbox-image` (`ISH_SANDBOX_IMAGE`) names
the image; without it `buildpack-deps:bookworm` is used, which has git, compilers and Python and is about 1 GB to
download once. An image that already has your project's tools saves installing them in every session.

- **Without a container nothing runs.** When there is no engine, it does not answer or the image does not start, `ish
  code` ends with `sandbox_unavailable`, in the terminal at the first prompt, which starts the container. It never goes
  on without the container.
- The container goes when the run or the session is over, with what was installed or written outside the workspace and
  with its background jobs, also with `--isolated`. Every session has a container of its own.
- `--config-dir`, `--log-dir` and `--db` must lie outside the workspace; a start that would put them into the container is
  refused. So is a workspace that holds your keys and logins. An open session is not loaded with another folder.
- A command can change and delete what is in the workspace. Read-only there are `.ish` and, where the workspace has a `.git`
  folder, `.git/hooks`, `.git/config` and `.git/config.worktree`. A missing `.ish` or `.git/hooks` is made as an empty folder
  before the container starts, and removed when it goes if it is still empty.
  Not protected: a `config.worktree` that is not there at the start; a protected name that is a link; and, without a `.git`
  folder, a repository a command makes (in a linked worktree the shared repository is protected, but the `.git` file that
  names it is not). `sandbox.limits` names these as
  `git_config_writable` and `hook_programs_writable`, and a call that made a protected name says which, after its output.
  Such a file or folder came from the sandbox: look at it before you run git there.
- Settings files, hooks, MCP servers and rules of the project are not used with a container: they would act on this
  machine. Your own hooks and MCP servers are, and act on this machine; the start and `/status` name them. Your rules about
  a server, an application's tool or a tool by its name count as always. When you have a rule about commands or files that
  asks or rejects, every other call that changes something is asked about, because rules cannot judge a path inside a
  container.
- With `--mode ask` you are asked as always. For a file outside the workspace the question does not show what it holds.
- `edit` refuses a file that changed since it was read. The last check and the write are two steps, so what another
  program writes between them, a background job or your editor in the workspace, is overwritten.
- ish keeps the output and the process numbers of commands in `/tmp/.ish` of the container. A command that deletes it
  loses its own output and is not ended with its call; the container's end still ends it. A command could also make up its
  own exit code; it cannot answer for another call.
- On a host with SELinux the labels are off for the container, so that your files keep theirs; the session's `sandbox.limits`
  says `selinux_labels_off`.
- A session goes on where it was started: one whose commands ran on this machine is refused with a container, and one of a
  container is refused without. Nothing stored changes. Go on as it was started, or start a new session.
  `container` and `container_network` go on with each other; the network is what you ask for now.
- Put no secret into a container: a command in it can read it and, with `container_network`, send it.

The boundary is the container engine's; `ish` does not test attempts to break out of it. Containers are tested with real
engines on Linux only: Docker, and Podman without root. Not covered are Docker without root, hosts with SELinux, and
Windows and macOS hosts.

In your own settings file, `"sandbox": "container"` and `"sandbox_image"` do the same for `ish code` and `serve-acp`, read
when they start. A project's file cannot ask for a container. While one of an agent that works on this machine is asked for
in your file, its sessions are refused unless the client names another sandbox.

### MCP servers and hooks from the settings files

A server whose program and file arguments lie outside the folders commands write in (a program on `PATH`, `npx`, `uvx`,
`docker`) starts as named. A server that names a file in such a folder, for example `node ./tools/server.js`, starts in
place only where the sandbox can keep that file from being changed (macOS, and Linux with a mount namespace) and the
file is the one that was trusted. A file behind a link is kept by neither; its bytes are compared at every start.
Elsewhere the server does not start, and an error says which one and why. Move the program out of the workspace, or turn
the sandbox off.

**What stays open:** what a program loads by itself from the workspace is not checked. `npx`, for example, may take a
package from the project's `node_modules`, which a command can change. Nor is a folder given as an argument
(`uv --directory ./mcp run server.py`, `npm --prefix ./tools`), or a file in a comma list or behind `@`.

While the sandbox is on, the `PATH` of a server and of a hook leaves out relative entries and folders that commands write
in, so that a `#!/usr/bin/env` script does not find its interpreter there. This holds for the servers an ACP client
names too, and one named by a plain name (`npx`) is never the `npx` of the workspace. A file the client
names by its path (`node ./server.js`) is the client's word: it starts as named, and its content is compared with
nothing, also where a command could have changed it.

A server that names a build product (`node ./dist/server.js`) is held back after each build until trust is answered
again.

Nor is a file outside the workspace that already has a second name (a hard link) inside it: it can be changed through
that name.

### Programs ish starts for itself

ish starts `git` for checkpoints, `docker` or `podman` for a container, `ps`, and the shell outside the sandbox. It looks
for them by name on `PATH` and passes over relative entries and every place a command of any of its sessions can write:
the folders of the sessions, the temporary folder of their commands and the folders mounted into a container, also
through a link. So `.venv/bin/git` in the workspace is not started, and the next `git` on `PATH` is. When there is no
other one, ish says so: a container does not start, and checkpoints of a repository say why files were not recorded.
These places are kept as long as the process of ish runs, for all its sessions: a program in the folder of one session is
passed over for the others too, also after that session ended. A new process does not know them, so keep no folder of a
project an agent worked in on `PATH`.
The same holds for an MCP server that a client or an application names by a plain name (`npx`) while commands are confined or run in a container: name
it by its absolute path to start one of the workspace. The program is looked up at each start of the server, so an
application that has both makes its `Sandbox` before the `McpClient`: before that, ish does not know which commands are confined. `ISH_BASH`, read only from the environment ish was started with, is taken as it is when it holds a path.

`git` itself is told to start nothing that the repository's settings name: no hooks, file system monitor, filters,
external diff or pager, and it fetches nothing, so no transport and no credential helper either.

### Changes during a turn

A running turn keeps the settings value it began with, also when the new one is stricter or trust is taken back; the
client's own option holds from the next command. To stop a turn that runs under the old value, cancel the turn or set
the option.

### What a command does not read

- Your keys and logins: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.config/gh`,
  `~/.docker/config.json`, `~/.netrc`, `~/.git-credentials`, `~/.cargo/credentials.toml`, `~/.cargo/credentials`,
  `~/.pypirc` and `~/.gem/credentials`, in `$HOME` and in the home folder the system records for you. `~/.npmrc` stays
  readable, because npm needs it to install.
- ish's own folders: its settings, sessions and stored outputs, `--config-dir`, `--log-dir` and the `--db` database.
  The file tools do not open them either. Where one of its files lies in a folder commands write in, as `sessions.db`
  in the project does, macOS and Linux with a mount namespace keep it closed; Linux without one cannot, and nowhere on
  Linux can a file be kept that does not exist yet. ish therefore makes its `settings.json` and `hook-files`, from which
  hooks and servers start, before the first command. For what stays open, `session.info` lists the limit
  `credentials_readable`.

Every other file you can read, a command can read. On Linux the names of the hidden files stay visible and only their
contents are closed. A key file that is made later in a folder commands may write in is not covered in calls that are
already running.

### What a command does not change

- `.ish`, git's settings and hooks, and those of submodules, where the system can keep them. Linux needs a mount
  namespace for that and cannot keep a file that does not exist yet. `git config` and changes to submodules may fail for
  this reason. On macOS, a submodule or a hook program with a non-ASCII name can also close a neighbour of a similar
  name: `müll` closes `mall` too.
- **Nested repositories are not covered:** the settings and hooks of a repository inside the workspace (not a submodule)
  can be changed, and a command can make a new one or point git at other settings. Look at what git would run before you
  use git outside the sandbox in a folder an agent worked in.
- `/tmp` itself.
- The place of the workspace folder. ish settles where the folder lies when the session opens and refuses to run commands
  once something else, such as a link, is in its place. Open the session again to work there.

### The temporary folder

`$TMPDIR` is a folder of the session's own. All its commands share it, and it holds their package caches (npm, pip, Go).
It is removed when the session closes, or stays while a background job still runs in it and with `--isolated`, whose jobs
outlive ish. The stored outputs beside it have their own rules.

On Linux, commands find a folder of their own at `/dev/shm`, so named semaphores and shared memory work (Python's
`multiprocessing`, for example). Without a mount namespace they do not: `/dev/shm` is then refused.

On macOS, many programs ask the system for the temporary folder before they look at `$TMPDIR`, and that folder is
refused. ish therefore puts a `mktemp` of its own first in `PATH`, points clang's module cache at `$TMPDIR`, and adds
`-Djava.io.tmpdir` to `JAVA_TOOL_OPTIONS`; every Java program then prints one line, `Picked up JAVA_TOOL_OPTIONS`, on
standard error. What still fails: `/usr/bin/mktemp` by its full path, a script that sets a `PATH` of its own, a program
that builds the path from `confstr` itself, `NSTemporaryDirectory()` (Swift and Objective-C tools, the cache of `xcrun`),
and Swift's module cache.

### What else is different

- No Unix socket is opened, so the Docker client does not work.
- A timeout or a cancel ends the shell's process group; a program that made a group of its own (`setsid`) runs on as a
  background job (on macOS, one in a session of its own may run on unlisted: see
  [Which processes ish can end](#which-processes-ish-can-end)). On Windows everything the call started is ended.
- A command has no controlling terminal: `/dev/tty` does not open, and a program that asks for a password there fails.
  A command can make a pseudo-terminal of its own (`openpty`, `script`, `expect`, Python's `pty`). Linux needs a mount
  namespace for that; without one they fail.
- On Linux a 32-bit program is ended with the signal `SIGSYS`.
- A server that an earlier call started is not reached with the network off, and a command cannot end it. It is one of
  the session's background jobs, which are listed and ended there.

## CLI permission modes

Choose a permission mode when starting `ish code` or `ish code run`:

```bash
ish code --workspace ./repo --mode ask
```

- **`ask`**: Shows each `bash`, `write` and `edit` call before it runs (the command and the folder it runs in, or
  the file's change, read from the call exactly as the tool reads it) and runs it only after you confirm. Control
  characters in what is shown are written as escapes (`\r`, `\u{1b}`), so a call cannot redraw the prompt. A call whose preview cannot be built,
  such as a `write` without a path, is refused. The whole call is printed, however long, and its first line (the folder, or the
  file) and its line and character counts are repeated directly above the question; a run of more than 20 blanks is printed as its length (`[6000 spaces]`), a line break that only one side of a replacement ends with is written `\n`, and lines of the current file that a `write` leaves
  unchanged are counted, not listed.
- **`readonly`**: Permits reading and inspecting files only.
- **`auto`**: Executes workspace-scoped operations without interactive prompts.

`ask` needs the interactive terminal: `ish code run --mode ask` exits with status 2 (a configuration error) before any
model request, because a headless run never prompts. Use `auto` or `readonly` for headless runs.

## Workspace file tools

- `read`, `write`, `edit`, `grep` and `glob` resolve paths inside the configured workspace root.
- With `--sandbox off` the `bash` tool only sets the working directory and limits the
  run. The process can still read other host files and use the network.
- In an SDK, create the `Sandbox` with `kernel_isolation` set to confine its commands
  (a `Sandbox` member, in every SDK). For untrusted code, use a container
  or VM with a minimal filesystem.

### Which processes ish can end

The processes a `bash` call starts are listed as background jobs and ended by `end_job` and by the close of a session
that is not isolated. How far that reaches depends on the system (when the job supervisor cannot run, less: see below).

- **Linux:** every process the call started, also one in a session of its own (`setsid`) or whose parent has ended.
- **macOS:** the processes in the call's session, whatever their process group, and their descendants. A process that
  has made a session of its own is listed and ended only while its parents, up to one in the call's session, all run.
  Once one of them has ended, it is neither listed nor ended: it runs on until it ends by itself or you stop it.
- **Windows:** every process the call started.

On macOS, and on a Linux without pidfds (before 5.3, or where their use is refused), a single process is signalled by
its number, after a look that it is still the one that was listed. Between the look and the signal there is a short
window: had the process ended and its number been given to a new one within it, the new one would get the signal. Linux
with pidfds and Windows signal the process itself, so there is no such window.

A process that ish did not start is never signalled. That includes one that another program starts when a command asks
it to, such as a container of a Docker daemon or a service of the system: ish neither lists it nor ends it.

### When the job supervisor cannot run

Each `bash` call runs under a small program, the job supervisor, that ish carries inside itself. On Linux ish starts
it from memory, and from the cache folder when that fails. On macOS and Windows it is started from the cache folder
(`ISH_CACHE_DIR`, else the user's cache folder). It cannot start when the system refuses to run it there, for example
because the folder is on a `noexec` mount or a policy forbids programs in it, or, on Linux and macOS, when no folder
for its socket can be used. In the first case set `ISH_CACHE_DIR` to a folder where programs may run.

**Linux and macOS:** the command still runs, and the run gets the warning `supervisor_fallback` once. ish then knows the
command's processes by their process group only.

- Kept: output, exit status, the timeout, cancelling, the CPU and memory limits the system supports, and the list of
  background jobs. `end_job`, and the close of a session that is not isolated, stop the processes that stayed in the group.
- Lost: a process that leaves the group (`setsid`, or a group of its own) is not listed and is not stopped by anything.
  No later ish process can find a background job again. The output of a background job is collected only while ish
  runs; a job that writes after that is ended by `SIGPIPE` or gets a write error. On Linux there is no cgroup for
  the call.

**Windows:** there is no such replacement. The `bash` call fails with `the job supervisor could not be started` and the
reason, and the command does not run. The file tools go on working.

When `ISH_JOB_SUPERVISOR` names a supervisor that cannot be started, the call fails on every system.

## Network and secrets

### Secrets in the environment

ish removes its own credentials from the environment of `bash` commands and of stdio MCP servers:

- the variables of the model providers' keys (such as `OPENAI_API_KEY` and `ANTHROPIC_API_KEY`), `ISH_ADMIN_API_KEY`,
  `LANGFUSE_SECRET_KEY` and `LANGTRACE_API_KEY`;
- for `bash`, also the variable `--api-key-env` names and those the `Sandbox` member `secret_env_vars` names;
- a key stored by `ish code login`, when a variable holds it;
- every variable whose value contains one of these secrets. A secret shorter than 16 characters is looked for only when
  `secret_env_vars` names it, and then only as the whole value.

Without `--isolated` a command, and always a stdio MCP server, gets only a fixed list of variables (`PATH`, `HOME`,
the locale, toolchain folders and similar), so other secrets are not passed on. With `--isolated` a command gets every
other variable: ish does not know which of them are secret.

ish does not change the environment of its own process. A command runs as the same user and may be able to read it, on
Linux through `/proc`. Remove other secrets from the environment before you start the program that uses ish.


### Hostname decisions

| SDK | Call |
| --- | --- |
| Python | `Security.check_domain` |
| TypeScript | `Security.checkDomain` |
| Rust | `Security::check_domain` |
| Go, C# | `Security.CheckDomain` |
| Java | `Security.checkDomain` |

- The result is a hostname allowlist decision, not an egress boundary.
- It does not intercept requests, resolve DNS, constrain redirects or filter
  traffic. Ports are not part of the decision.

### Secret masking

- `SecretMasker` (in every SDK) redacts values that the application
  registered with `register`.
- They do not discover secrets automatically.

A session and a headless run of `ish code` hide more: the provider keys in the environment and the key in use, the
credentials of MCP servers, the secrets the agent was given, and text with the form of a key, such as the value in
`password = "..."`. They hide it in what is stored and shown and in what the model reads.

**`[redacted]` in what the model reads stands for text that is still in the file.** `write` and `edit` refuse to put
more `[redacted]` into a file than it, or the text an edit replaces, has now: the value would be lost. The model is told
to change the lines around it, or the value itself with a command. A command is not checked for this. A file that
really holds the text `[redacted]` can be changed like any other.

The files that hold the whole output of a command or a background job are masked in place:

- While the command or the job runs, its file holds what it printed. Only the user of the system can read it, and ish
  masks what it reads from it.
- The files of a copied session, and those a crash left, are masked with the secrets the host knows. One that only the
  session's own agent knows is looked for once that session is opened and its agent is made.
- A file is not looked at again for a secret that became known after the file was masked.

### `web.fetch_page`

The Rust-managed `web.fetch_page` operation is a separate HTTP path:

- It resolves and pins each destination.
- It rejects non-public addresses by default.
- It disables automatic redirects and validates every redirect target.
- It has no configurable public-host allowlist and does not constrain shell
  traffic.

When untrusted code needs restricted network access, enforce egress at the
container or VM boundary and block direct connections around the gateway.

## Programmatic safety controls across SDKs

Combine `Permissions`, secret masking and the Rust-backed hostname
decision where your SDK exposes it. A hostname decision alone does not secure
outbound traffic.

With a `root_dir`, a permission check judges a path as written and as the file
tools open it, links followed. A rule's pattern is read like a path, and a rule
that can match nothing is refused. The check can follow only the links of the
machine it runs on. For a sandbox elsewhere, such as a container or one your app
supplies, it judges the text: a link there can lead where no rule saw, so keep
what must not be read out of that sandbox.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
from ish import Permissions, SecretMasker

permissions = Permissions(
    rules=[{"paths": [".env*", "secrets/**"], "operations": ["read", "write"], "mode": "deny"}],
    default_mode="allow",
)
masker = SecretMasker()
masker.register("ghp_example_token", provenance="env")

decision = permissions.check(".env", operation="read")
print("Read .env allowed:", decision.allowed)
print("Masked:", masker.mask("Authorization: Bearer ghp_example_token"))
masker.close()
permissions.close()
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Permissions, SecretMasker } from "ish-harness";

const permissions = new Permissions({
  rules: [{ paths: [".env*", "secrets/**"], operations: ["read", "write"], mode: "deny" }],
  default_mode: "allow",
});
const masker = new SecretMasker();
try {
  masker.register("ghp_example_token", { provenance: "env" });

  const decision = permissions.check(".env", { operation: "read" });
  console.log("Read .env allowed:", decision.allowed);
  console.log("Masked:", masker.mask("Authorization: Bearer ghp_example_token"));
} finally {
  masker.close();
  permissions.close();
}
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::types::{PermissionRule, PermissionsCheckRequest, SecurityMaskerRegisterRequest};
use ish_harness::{errors::Error, Permissions, PermissionsOptions, SecretMasker, SecretMaskerOptions};

fn main() -> Result<(), Error> {
    let permissions = Permissions::new(
        PermissionsOptions::new()
            .rules([PermissionRule::new().paths([".env*", "secrets/**"]).operations(["read", "write"]).mode("deny")])
            .default_mode("allow"),
    )?;
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    masker.register_with("ghp_example_token", SecurityMaskerRegisterRequest::new().provenance("env"))?;

    let decision = permissions.check_with(".env", PermissionsCheckRequest::new().operation("read"))?;
    println!("Read .env allowed: {}", decision.allowed);
    println!("Masked: {}", masker.mask("Authorization: Bearer ghp_example_token")?);

    masker.close()?;
    permissions.close()
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

func main() {
	permissions := must(ish.NewPermissions(ish.PermissionsOptions{
		Rules: []types.PermissionRule{{
			Paths:      &[]string{".env*", "secrets/**"},
			Operations: &[]string{"read", "write"},
			Mode:       new("deny"),
		}},
		DefaultMode: new("allow"),
	}))
	defer permissions.Close()

	masker := must(ish.NewSecretMasker(ish.SecretMaskerOptions{}))
	defer masker.Close()
	must(masker.RegisterWith("ghp_example_token", types.SecurityMaskerRegisterRequest{Provenance: new("env")}))

	decision := must(permissions.CheckWith(".env", types.PermissionsCheckRequest{Operation: new("read")}))
	fmt.Println("Read .env allowed:", decision.Allowed)
	fmt.Println("Masked:", must(masker.Mask("Authorization: Bearer ghp_example_token")))
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using Ish.Harness;
using Ish.Harness.Types;

using var permissions = new Permissions
{
    Rules = [new() { Paths = [".env*", "secrets/**"], Operations = ["read", "write"], Mode = "deny" }],
    DefaultMode = "allow",
};
using var masker = new SecretMasker();
masker.Register("ghp_example_token", provenance: "env");

var decision = permissions.Check(".env", operation: "read");
Console.WriteLine($"Read .env allowed: {decision.Allowed}");
Console.WriteLine($"Masked: {masker.Mask("Authorization: Bearer ghp_example_token")}");
```

</TabItem>
<TabItem value="java" label="Java">

```java
import io.github.ishharness.Permissions;
import io.github.ishharness.PermissionsOptions;
import io.github.ishharness.SecretMasker;
import io.github.ishharness.SecretMaskerOptions;
import io.github.ishharness.types.PermissionRule;
import io.github.ishharness.types.PermissionsCheckRequest;
import io.github.ishharness.types.SecurityMaskerRegisterRequest;
import java.util.List;

public class SafetyControls {
  public static void main(String[] args) {
    try (var permissions =
            new Permissions(
                new PermissionsOptions()
                    .withRules(
                        List.of(
                            new PermissionRule()
                                .withPaths(List.of(".env*", "secrets/**"))
                                .withOperations(List.of("read", "write"))
                                .withMode("deny")))
                    .withDefaultMode("allow"));
        var masker = new SecretMasker(new SecretMaskerOptions())) {
      masker.register("ghp_example_token", new SecurityMaskerRegisterRequest().withProvenance("env"));

      var decision = permissions.check(".env", new PermissionsCheckRequest().withOperation("read"));
      System.out.println("Read .env allowed: " + decision.getAllowed());
      System.out.println("Masked: " + masker.mask("Authorization: Bearer ghp_example_token"));
    }
  }
}
```

</TabItem>
</Tabs>
