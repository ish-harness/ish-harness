# Coordinated package release

One commit on `main` becomes one release. CI tests it and builds every package, the **Release all packages** workflow
(`.github/workflows/release-all.yml`) prepares those same files, waits once for approval, and publishes them: the Rust crates to
crates.io, the Python wheels and source distribution to PyPI, `Ish.Harness` to NuGet, the Java package to Maven Central, the npm
package, the Go module tags, and a GitHub release with the `ish` binaries. The wheels, source distribution, npm tarball,
NuGet package, jars, native libraries and `ish` archives are the files CI built and tested (with the owner's certificates the
macOS and Windows `ish` binaries are signed during the release). Only the crates and the generated Go module commit are made
during the release, from the same source commit.

## What must be green

Nothing is published unless all of this holds for the exact commit:

1. The CI run is a completed, successful **push** run on `main` of this repository, and its commit is the head of `main`. Pull
   request runs, manual CI runs and forks are refused. When `main` has moved past a commit that passed and its version is not
   released, the release run fails and says what to run; it ends quietly only when there was nothing to release (the version,
   or a higher one, is already tagged).
2. Conformance passed for that commit, in a workflow of its own: `.github/workflows/parity.yml` runs on the same push to `main`,
   beside CI (CI does not call it). It runs every case in all six SDKs on Linux x86-64, Linux ARM64, macOS ARM64 and Windows
   x86-64, a sample of the fault-injection and mutation pairs, and the comparison of the four platform reports. The release needs a
   successful push run of both workflows and goes on from whichever finishes second. It looks up each conformance job by name; a
   skipped, cancelled, failed or missing one stops the release. A later push to `main` cancels a conformance run still in
   progress, so when CI is green and nothing is released, look at the conformance run.
3. The CI run still holds every package artifact, and the prepared set passes its checks (names, versions, checksums, and the
   native libraries inside the NuGet package and the jar). The six `ish` archives come from CI's `ish-release-tarball` job (Linux)
   and from `.github/workflows/ish-binaries.yml`, which CI calls (macOS and Windows). Each binary was started on a runner of its
   own system and architecture. macOS and Windows: `--version`, `code --help`, an ACP `initialize` over stdio and one tool call
   against a local stub model. Linux: `--version` and one `code run` against a stub model, in clean Debian and Alpine containers.
   The release starts all six again with the macOS and Windows steps before it publishes anything.
4. A reviewer approves the `release-approval` environment.
5. Each publishing job finds its registry either without this version or holding exactly the prepared files.

Conformance does not run on pull requests. Before merging a release candidate, run it on the candidate's branch, with every
fault-injection and mutation pair instead of a sample (this takes hours):

```bash
gh workflow run parity.yml --ref <candidate branch> -f full_sweep=true
```

The full sweep also runs on `main` every Sunday. The release does not check for it.

## Approval and registry configuration

The `release-approval` environment is required, with at least one required
reviewer and deployments limited to protected branches. Without the reviewer,
every green push to `main` with a new version would publish by itself; the workflow
cannot check this setting, so check it before a release. Only `release-approval`
should require a human reviewer. The registry environments (`crates-io`, `pypi`,
`nuget`, `maven-central`, and `npm`) must not have required-reviewer rules; they
hold credentials and scope OIDC identities.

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

1. Set the new version (the workspace version in `Cargo.toml` is the source; `scripts/check_package_versions.py` names every place
   that must match), add the `CHANGELOG.md` entry, and run the full conformance sweep on the branch as shown above.
2. Merge to `main` and let both CI and the conformance workflow (**Cross-SDK Behavioral Parity**) finish. The release workflow
   starts by itself once both have succeeded. When `v<version>` is already tagged it ends there: a
   later push that does not change the version is not a release.
3. The workflow validates the CI run, downloads its packages and uploads one prepared release artifact with a manifest.
4. Approve the single deployment to `release-approval`. The macOS and Windows `ish` binaries are then signed and started (see
   below); only when all of that succeeded do six jobs publish in parallel:
   - **crates.io**: the crates in dependency order.
   - **PyPI**: four platform wheels and the source distribution.
   - **NuGet**, **Maven Central** and **npm**: one package each, bundling the native library of every platform.
   - **Go**: `sdks/go/v<version>` and one tag for each platform module, `sdks/go/native/<goos>-<goarch>/v<version>` for
     `linux-amd64`, `linux-arm64`, `darwin-arm64` and `windows-amd64`. All five are pushed together or not at all.
5. When all six succeeded, `verify-registries` reads every registry back and compares it with the prepared files.
6. Only then does the last job create the `v<version>` tag and the GitHub release, with the six `ish` archives (Linux, macOS and
   Windows, each x86-64 and ARM64) and their sha256 files. The tag therefore marks a release that is complete everywhere.

## Signing the `ish` binaries

The `sign-binaries` job runs in the `release-signing` environment, one runner of each macOS and Windows target. The secrets
below belong to that environment only; restrict the environment to protected branches. Only the signing step reads them.

| Secret | Content |
| --- | --- |
| `MACOS_CERTIFICATE_P12_BASE64` | A "Developer ID Application" certificate with its private key, exported from Keychain Access as a `.p12`, then `base64 -i certificate.p12` |
| `MACOS_CERTIFICATE_PASSWORD` | The password of that export |
| `MACOS_NOTARY_KEY_P8_BASE64` | An App Store Connect API key (`AuthKey_<id>.p8`, role Developer or higher), then `base64 -i AuthKey_<id>.p8` |
| `MACOS_NOTARY_KEY_ID` | The key's ID |
| `MACOS_NOTARY_ISSUER_ID` | The issuer ID shown above the list of team keys |
| `WINDOWS_CERTIFICATE_PFX_BASE64` | An Authenticode code signing certificate with its private key as a `.pfx`, then `[Convert]::ToBase64String([IO.File]::ReadAllBytes("certificate.pfx"))` |
| `WINDOWS_CERTIFICATE_PASSWORD` | The password of that file |

Publicly trusted code signing certificates issued since June 2023 keep their key in hardware or in a cloud service and cannot be
exported to a `.pfx`. For such a certificate the Windows branch of `scripts/sign_ish_release.py` must call the issuer's signing
tool instead.

Without the secrets of a platform its binaries are published as CI built them (macOS: ad-hoc signed; Windows: unsigned), and the
job summary, the release notes and the file listing of the release ("not signed" after the file's name) say so. With some but
not all of a platform's secrets, or when signing or notarization fails, the release stops before anything is published. Each CI
run exercises the same signing code on a copy of the binary, with a throw-away certificate and no secrets; notarization,
timestamps and a trusted certificate are first used in a release. The signature is made before the published sha256. The job
supervisor embedded in `ish` is not signed with these certificates.

Once the certificates exist, set the **repository** variable `REQUIRE_SIGNED_RELEASE` to `true` (Settings, Secrets and variables,
Actions, Variables). A platform whose secrets are then missing (an environment renamed, a secret removed) stops the release before
anything is published, instead of going out unsigned. It is a repository variable so that it stays when the environment does
not. Leave it unset, or `false`, to release unsigned as described above; any other value stops the signing job. Linux binaries are
never signed.

## When a release fails part-way

A version is immutable and comes from one commit. When the fault is in the repository, so that finishing needs another commit
and some registry already has the version, **release the next version**: raise the version and release as usual. The part-published
one stays as it is. Before any publish job runs, `check-registries` asks every registry and stops the whole release when one holds
the version from another build or commit, or does not answer.

When the fault was outside the repository (an outage, a token, a rejected upload), re-run the failed jobs of the same workflow run. The prepared files are kept for 90 days, and so is the run's own copy of the
test-only library the Go tag job tests with. Each publishing job first compares what
its registry holds with those files: identical files are left alone, missing ones are published, and a difference fails the job.
A crate version published from another commit fails too. An unreachable registry is an error, never read as "not published".

To start again from CI's files, use **Actions → Release all packages** on `main`, enter the successful CI run ID, and set `publish`
to `true`. The same conditions apply, and CI keeps its artifacts for 7 days. If `main` has moved on, the old commit can no
longer be released this way: re-run the failed jobs instead.

- **Maven Central**: the job saves the Central deployment ID as the artifact `ish-maven-deployment`. A re-run asks Central about
  that deployment instead of uploading the coordinate again. A new workflow run does not see the artifact: enter the ID (from the
  job log) as `maven_deployment_id`. Before it sends the bundle, the job saves the artifact
  `ish-maven-upload-started-<version>` (commit, version, time). When no ID is known and an earlier upload may exist (that
  artifact of any release run, or a re-run of the job's run, or GitHub not answering), the job first waits up to 30 minutes for
  Central to report the version published or to serve it, and uploads only if neither happens: an upload whose answer was lost is
  then not sent twice. A first release has no such record and uploads at once. A publication that Central does not report as published while some files are served stops the
  job; look at it in the Central Portal.
- **GitHub release**: a draft left by an interrupted run is completed by the re-run (its files are replaced by this run's and it
  is published). A published release is checked: a signed macOS or Windows binary must equal the approved unsigned binary once
  the signature is taken off.

## Pinned actions, images and toolchain

Every action in the workflows is pinned to a commit, with its version in a comment, and every container image to a digest. The
manylinux images that build the Linux library are in `scripts/build_native_library.py`. `RUST_TOOLCHAIN` is set once in each
workflow, and CI fails when the values differ. To update a pin, resolve the new tag to its commit
(`gh api repos/<owner>/<repo>/git/ref/tags/<tag>`, and `git/tags/<sha>` for an annotated tag). No job that can publish restores a
build cache.
