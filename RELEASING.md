# Coordinated package release

Use the **Release all packages** workflow to publish the Rust crates, Python
wheel/source distribution, .NET NuGet packages, and Java Maven artifacts as one
coordinated release. The release workflow reuses native libraries and Python
wheels from a successful CI run; it does not rebuild them.

## Approval gate configuration

The `release-approval` environment is configured to require Harish's approval
and accepts deployments from protected branches. This is the one human approval
gate for a coordinated release.

Keep the existing `crates-io`, `pypi`, `nuget`, and `maven-central` environment
names and their secrets/trusted-publisher configuration. Remove reviewer
requirements from those four registry environments after the new publisher
workflows reach `main`, so the publisher workflows do not pause for a second
approval. Keep their secrets and trusted-publisher configuration. The release
workflow filenames are part of the existing OIDC trusted-publisher
configuration and must remain unchanged.

## Publish

1. Let the `CI` workflow finish successfully on `main`. Its run must have the
   four `ish-wheel-*` and four `ish-c-abi-*` artifacts and must be for the exact
   current `main` commit. Artifacts are retained for seven days.
2. In **Actions → Release all packages**, select the `main` branch.
3. Enter the successful CI run ID in `ci_run_id` and set `publish` to `true`.
4. The workflow validates the run and artifacts, builds the Python source
   distribution, assembles the NuGet and Java packages from those CI native
   libraries, and uploads a release manifest.
5. Approve the deployment to `release-approval`. The workflow then dispatches
   the existing publisher workflows and waits for all four to finish.

The publisher workflows retain their existing paths:

- `.github/workflows/publish-crates.yml`
- `.github/workflows/release-pypi.yml`
- `.github/workflows/release-nuget.yml`
- `.github/workflows/release-maven.yml`

Each publisher receives the coordinated workflow run ID and retrieves its
prepared package from that run. Run the coordinator from `main`; it rejects
other branches and CI runs from a different commit.

If crates.io reports a temporary new-crate rate limit, the publisher may have
already published earlier crates in dependency order. Wait until the time in
the crates.io response, then rerun the failed release with a fresh coordinator
run. The crate publishing script skips versions already present on crates.io.
