# Coordinated package release

The **Release all packages** workflow runs after successful CI on `main`. It
prepares the release from the exact tested commit, then pauses once at the
`release-approval` environment. After approval, jobs in that same
`.github/workflows/release-all.yml` workflow publish Rust crates, Python wheels,
NuGet packages, Maven artifacts, and the npm package, and create the Go module
tag. CI-built native libraries, Python wheels, and the npm tarball are reused.

## Approval and registry configuration

Only `release-approval` should require a human reviewer. The registry
environments (`crates-io`, `pypi`, `nuget`, `maven-central`, and `npm`) must not
have required-reviewer rules; they hold credentials and scope OIDC identities.

Trusted publishers that match an individual workflow filename must be updated
to the consolidated filename `.github/workflows/release-all.yml` (provider UIs
usually ask for the filename `release-all.yml`, without the directory prefix):

- **PyPI**: publisher owner `ish-harness`, repository `ish-harness`, workflow
  `release-all.yml`, environment `pypi`.
- **npm**: publisher owner `ish-harness`, repository `ish-harness`, workflow
  `release-all.yml`, environment `npm`.
- **NuGet**: trusted publishing owner `ish-harness`, repository `ish-harness`,
  workflow `release-all.yml`, environment `nuget`.
- **crates.io**: this workflow currently uses the `CARGO_REGISTRY_TOKEN` secret
  in the `crates-io` environment. If switching to crates.io Trusted Publishing,
  register owner `ish-harness`, repository `ish-harness`, workflow
  `release-all.yml`, environment `crates-io`, and update the job to exchange its
  OIDC token for a short-lived Cargo token.
- **Maven Central**: this workflow uses the Maven Central user-token and GPG
  signing secrets stored in `maven-central`; it does not use workflow OIDC.

Keep all listed environments and their secrets. Only the trusted-publisher
workflow identity changes. The workflow needs the `id-token: write` permission
for the PyPI, npm, and NuGet publishing jobs.

## Release steps

1. Let CI finish successfully on `main`. The coordinator validates the tested
   run and its four Python wheel artifacts, four native library artifacts, and
   tested npm tarball.
2. The coordinator checks out the tested commit, builds the Python source
   distribution, and assembles the NuGet and Java packages from CI's native
   libraries. It uploads one prepared release artifact and manifest.
3. Approve the single deployment to `release-approval`. Registry publishing
   jobs then run in parallel from the same workflow and consume that artifact.

For a deliberate retry, use **Actions → Release all packages** on `main`, enter
the successful CI run ID, and set `publish` to `true`. The selected CI run must
be successful on `main` and match the current source commit.

The npm job skips publication if the exact version already exists. The Go tag
job treats an existing `sdks/go/v<version>` tag at the approved commit as a
successful no-op. Crate publishing is dependency ordered and may partially
complete before a registry rate limit; the script skips crate versions already
published when a later release run retries.
