# Coordinated package release

The **Release all packages** workflow automatically starts after a successful
`CI` run on `main`. It prepares the Rust crate source, Python wheels and source
distribution, .NET NuGet packages, Java Maven artifacts, and the tested npm
tarball, then pauses once at `release-approval`. After approval it publishes the
prepared packages and creates the Go module tag. Native libraries, Python
wheels, and the npm tarball are reused from CI; they are not rebuilt for release.

## Approval gate configuration

The `release-approval` environment is configured to require Harish's approval
and accepts deployments from protected branches. This is the one human approval
gate for a coordinated release.

Keep the existing `crates-io`, `pypi`, `nuget`, `maven-central`, and `npm` environment
names and their secrets/trusted-publisher configuration. Remove reviewer
requirements from those registry environments after the publisher
workflows reach `main`, so the publisher workflows do not pause for a second
approval. Keep their secrets and trusted-publisher configuration. The npm OIDC
trusted publisher must identify `.github/workflows/release-npm.yml` and use the
`npm` environment; no npm token secret is used. Publisher workflow filenames
are part of registry trust configuration and must remain unchanged.

## Publish

1. Let `CI` finish successfully on `main`. The coordinator checks that the run
   produced four `ish-wheel-*` artifacts, four `ish-c-abi-*` artifacts, and the
   `ish-typescript-npm-tarball`. Artifacts are retained for seven days.
2. The coordinator checks out the exact commit tested by CI, builds the Python
   source distribution, assembles NuGet and Java packages from the tested
   native libraries, and uploads the complete release manifest.
3. Approve the single deployment to `release-approval`. The coordinator then
   dispatches the registry publishers and Go tag workflow and waits for them.

For a deliberate retry or manually selected successful CI run, use **Actions →
Release all packages** on `main`, enter its `ci_run_id`, and set `publish` to
`true`. The selected CI run must be successful and correspond to the current
`main` commit.

The publisher workflows retain their existing paths:

- `.github/workflows/publish-crates.yml`
- `.github/workflows/release-pypi.yml`
- `.github/workflows/release-nuget.yml`
- `.github/workflows/release-maven.yml`
- `.github/workflows/release-npm.yml`
- `.github/workflows/release-go.yml`

Each publisher receives the coordinated workflow run ID and retrieves its
prepared package from that run. npm publication uses OIDC trusted publishing
with provenance and skips cleanly if the exact version is already on npm. The
Go workflow creates `sdks/go/v<version>` only after the same approval and treats
an existing tag at the approved commit as a successful no-op.

If crates.io reports a temporary new-crate rate limit, the publisher may have
already published earlier crates in dependency order. Wait until the time in
the crates.io response, then rerun the failed release with a fresh coordinator
run. The crate publishing script skips versions already present on crates.io.
