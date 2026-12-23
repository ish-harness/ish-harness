---
id: sandboxing-and-safety
title: Sandboxing and Permissions
slug: /coding-cli/sandboxing-and-safety
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Sandboxing and Permissions

Coding agents can apply file-operation rules and mask values that the
application has registered. These controls do not turn an ordinary shell
command into a filesystem or network sandbox.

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
- The `bash` tool only sets the working directory and limits the
  run. The process can still read other host files and use the network.
- For stronger isolation create the `Sandbox` with `kernel_isolation` set
  (a `Sandbox` member, in every SDK). For untrusted code, use a container
  or VM with a minimal filesystem.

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
