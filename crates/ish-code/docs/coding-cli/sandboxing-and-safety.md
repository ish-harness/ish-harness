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
- MCP servers and hooks are not confined. Commands do not change a program they are configured to run where the system
  can keep it, but files such a program loads itself are not covered. Nor is a file outside the workspace that already
  has a second name (a hard link) inside it: it can be changed through that name.

### What a command does not read

- Your keys and logins: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.config/gh`,
  `~/.docker/config.json`, `~/.netrc`, `~/.git-credentials`, `~/.cargo/credentials.toml`, `~/.cargo/credentials`,
  `~/.pypirc` and `~/.gem/credentials`, in `$HOME` and in the home folder the system records for you. `~/.npmrc` stays
  readable, because npm needs it to install.
- ish's own folders: its settings, sessions and stored outputs, `--config-dir`, `--log-dir` and the `--db` database.
  The file tools do not open them either.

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

## Network and secrets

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
