#!/usr/bin/env python3
"""Sign the released macOS and Windows `ish` binaries, and assemble the release set (standard library only).

    sign_ish_release.py sign --binary PATH --target TRIPLE [--self-test]
    sign_ish_release.py assemble --prepared DIR --signed DIR --out DIR

`sign` signs one binary in place with the certificate named by the environment, on the system it belongs to:

  macOS    MACOS_CERTIFICATE_P12_BASE64, MACOS_CERTIFICATE_PASSWORD (a "Developer ID Application" certificate with its key),
           MACOS_NOTARY_KEY_P8_BASE64, MACOS_NOTARY_KEY_ID, MACOS_NOTARY_ISSUER_ID (an App Store Connect API key).
           Signs with the hardened runtime and a secure timestamp, then has Apple notarize the binary. A bare executable
           cannot carry a stapled ticket: macOS looks the notarization up online.
  Windows  WINDOWS_CERTIFICATE_PFX_BASE64, WINDOWS_CERTIFICATE_PASSWORD (a code signing certificate with its key).
           Authenticode, SHA-256, with an RFC 3161 timestamp.

With none of its platform's variables set the binary is left as built (ad-hoc signed on macOS, unsigned on Windows) and
the result says so. With some but not all of them set, or when any step of signing fails, it exits non-zero. `--self-test`
is for a throw-away self-signed certificate in a test run (ish-binaries.yml): it needs no notary key, asks no timestamp server
and notarizes nothing. On Windows no system trusts such a certificate, so there it requires an intact signature made with
exactly that certificate; without --self-test the signature must be trusted and timestamped. It prints `signed=true|false` and `notarized=true|false`, also into $GITHUB_OUTPUT.

`assemble` takes the prepared release archives (`<prepared>/ish-*`) and, from `<signed>`, one `status-<target>.json` per
macOS and Windows target (with the new archive and its sha256 beside it when that binary was signed), and writes
`<out>/ish/` (the files to publish), `<out>/signing.json`, `<out>/notes.md` (the signing statement of the release notes) and
`<out>/assets.txt` (one published file a line, as `gh release create` takes it: `name`, or `name#label` where the label, which
the release page shows in place of the name, says that the binary is not signed).
It fails unless every target is present and every archive passes `package_ish_release.py check`.
"""

from __future__ import annotations

import argparse
import base64
import glob
import json
import os
import pathlib
import re
import secrets
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import package_ish_release as packager  # noqa: E402

VARIABLES = {
    "macos": ("MACOS_CERTIFICATE_P12_BASE64", "MACOS_CERTIFICATE_PASSWORD", "MACOS_NOTARY_KEY_P8_BASE64", "MACOS_NOTARY_KEY_ID",
              "MACOS_NOTARY_ISSUER_ID"),
    "windows": ("WINDOWS_CERTIFICATE_PFX_BASE64", "WINDOWS_CERTIFICATE_PASSWORD"),
}
NOTARY_VARIABLES = VARIABLES["macos"][2:]
SIGNED_TARGETS = [target for target in packager.TARGETS if packager.system_of(target) != "linux"]
TIMESTAMP_SERVER = "http://timestamp.digicert.com"
# Self-test on Windows. The certificate chain is not trusted, which PowerShell reports as UnknownError; a missing signature is
# NotSigned and a changed file HashMismatch. UnknownError also covers other faults of a chain, so the signer must be exactly the
# certificate of this run.
SELF_TEST_CHECK = """
$ErrorActionPreference = 'Stop'
$expected = [Security.Cryptography.X509Certificates.X509Certificate2]::new($env:ISH_CHECK_PFX, $env:WINDOWS_CERTIFICATE_PASSWORD)
$signature = Get-AuthenticodeSignature -LiteralPath $env:ISH_CHECK_BINARY
"status $($signature.Status), signer $($signature.SignerCertificate.Thumbprint), expected $($expected.Thumbprint)"
if ("$($signature.Status)" -notin 'Valid', 'UnknownError') { exit 1 }
if ($signature.SignerCertificate.Thumbprint -ne $expected.Thumbprint) { exit 1 }
"""


def tool(step: str, command: list[str], env: dict[str, str] | None = None) -> str:
    """Run one signing tool. A failure names the step and shows the tool's output, never the command: it holds passwords.

    `security` and `signtool` take a password only as an argument, which every process of the machine can read while the tool
    runs. That is acceptable only on a single-use runner such as GitHub's: do not sign on a shared or self-hosted machine.
    """
    done = subprocess.run(command, capture_output=True, text=True, errors="replace", env=env)
    if done.returncode != 0:
        raise SystemExit(f"signing failed: {step} (exit status {done.returncode})\n{done.stdout}\n{done.stderr}")
    return done.stdout


def credentials(system: str, self_test: bool) -> dict[str, str] | None:
    """The platform's variables, None when none is set; a partial set is refused."""
    needed = [name for name in VARIABLES[system] if not (self_test and name in NOTARY_VARIABLES)]
    present = [name for name in VARIABLES[system] if os.environ.get(name)]
    if not present:
        return None
    missing = [name for name in needed if name not in present]
    if missing:
        raise SystemExit(f"signing is half configured: {', '.join(present)} set, {', '.join(missing)} missing")
    return {name: os.environ.get(name, "") for name in VARIABLES[system]}


def decoded(value: str, path: pathlib.Path, name: str) -> pathlib.Path:
    try:
        data = base64.b64decode("".join(value.split()), validate=True)
    except ValueError:
        raise SystemExit(f"{name} is not base64") from None
    path.write_bytes(data)
    path.chmod(0o600)
    return path


def sign_macos(binary: pathlib.Path, values: dict[str, str], scratch: pathlib.Path, self_test: bool) -> bool:
    certificate = decoded(values["MACOS_CERTIFICATE_P12_BASE64"], scratch / "certificate.p12", "MACOS_CERTIFICATE_P12_BASE64")
    keychain, password = str(scratch / "signing.keychain-db"), secrets.token_urlsafe(24)
    searched = re.findall(r'"(.*)"', tool("list keychains", ["security", "list-keychains", "-d", "user"]))
    tool("create the keychain", ["security", "create-keychain", "-p", password, keychain])
    try:
        tool("keep the keychain unlocked", ["security", "set-keychain-settings", "-lut", "3600", keychain])
        tool("unlock the keychain", ["security", "unlock-keychain", "-p", password, keychain])
        tool("import the certificate", ["security", "import", str(certificate), "-k", keychain, "-f", "pkcs12",
                                        "-P", values["MACOS_CERTIFICATE_PASSWORD"], "-T", "/usr/bin/codesign"])
        tool("allow codesign to use the key", ["security", "set-key-partition-list", "-S", "apple-tool:,apple:", "-s",
                                               "-k", password, keychain])
        tool("search the keychain", ["security", "list-keychains", "-d", "user", "-s", keychain, *searched])
        found = dict(re.findall(r'\b([0-9A-F]{40}) "([^"]+)"', tool("find the identity",
                                ["security", "find-identity", "-p", "codesigning", keychain])))
        if len(found) != 1:
            raise SystemExit(f"signing failed: the .p12 holds {len(found)} code signing identities, expected one")
        identity, name = next(iter(found.items()))
        if not self_test and not name.startswith("Developer ID Application:"):
            raise SystemExit(f"signing failed: {name!r} is not a Developer ID Application certificate")
        tool("codesign", ["codesign", "--force", "--options", "runtime", "--timestamp=none" if self_test else "--timestamp",
                          "--sign", identity, "--keychain", keychain, str(binary)])
        tool("verify the signature", ["codesign", "--verify", "--strict", "--verbose=2", str(binary)])
    finally:
        subprocess.run(["security", "list-keychains", "-d", "user", "-s", *searched], capture_output=True)
        subprocess.run(["security", "delete-keychain", keychain], capture_output=True)
    if self_test:
        return False
    key = decoded(values["MACOS_NOTARY_KEY_P8_BASE64"], scratch / "notary.p8", "MACOS_NOTARY_KEY_P8_BASE64")
    login = ["--key", str(key), "--key-id", values["MACOS_NOTARY_KEY_ID"], "--issuer", values["MACOS_NOTARY_ISSUER_ID"]]
    upload = scratch / "notarize.zip"
    tool("zip for notarization", ["ditto", "-c", "-k", str(binary), str(upload)])
    answer = json.loads(tool("notarize", ["xcrun", "notarytool", "submit", str(upload), *login, "--wait", "--timeout", "45m",
                                          "--output-format", "json"]))
    if answer.get("status") != "Accepted":
        log = subprocess.run(["xcrun", "notarytool", "log", str(answer.get("id")), *login], capture_output=True, text=True).stdout
        raise SystemExit(f"signing failed: notarization ended {answer.get('status')!r}\n{log}")
    print(f"notarized: submission {answer.get('id')}")
    return True


def find_signtool() -> str:
    found = shutil.which("signtool")
    if found:
        return found
    kits = pathlib.Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Windows Kits/10/bin"
    candidates = sorted(glob.glob(str(kits / "10.*/x64/signtool.exe")),
                        key=lambda path: [int(part) for part in pathlib.Path(path).parts[-3].split(".")])
    if not candidates:
        raise SystemExit("signing failed: signtool.exe is not installed")
    return candidates[-1]


def sign_windows(binary: pathlib.Path, values: dict[str, str], scratch: pathlib.Path, self_test: bool) -> None:
    certificate = decoded(values["WINDOWS_CERTIFICATE_PFX_BASE64"], scratch / "certificate.pfx", "WINDOWS_CERTIFICATE_PFX_BASE64")
    signtool = find_signtool()
    stamp = [] if self_test else ["/tr", TIMESTAMP_SERVER, "/td", "SHA256"]
    tool("signtool sign", [signtool, "sign", "/fd", "SHA256", *stamp, "/f", str(certificate),
                           "/p", values["WINDOWS_CERTIFICATE_PASSWORD"], str(binary)])
    if self_test:
        env = dict(os.environ, ISH_CHECK_PFX=str(certificate), ISH_CHECK_BINARY=str(binary))
        script = base64.b64encode(SELF_TEST_CHECK.encode("utf-16-le")).decode()  # no quoting on the way to PowerShell
        print(tool("check the self-test signature", ["pwsh", "-NoProfile", "-NonInteractive", "-EncodedCommand", script], env))
    else:
        tool("signtool verify", [signtool, "verify", "/pa", "/tw", str(binary)])


def sign(args) -> int:
    system = packager.system_of(args.target)
    if system == "linux":
        raise SystemExit("Linux binaries are not signed")
    values = credentials(system, args.self_test)
    signed = notarized = False
    if values is None:
        print(f"::notice::{args.target}: no signing certificate is configured; the binary stays "
              f"{'ad-hoc signed, not notarized' if system == 'macos' else 'unsigned'}")
    else:
        with tempfile.TemporaryDirectory() as scratch:
            if system == "macos":
                notarized = sign_macos(args.binary.resolve(), values, pathlib.Path(scratch), args.self_test)
            else:
                sign_windows(args.binary.resolve(), values, pathlib.Path(scratch), args.self_test)
        signed = True
    outputs = f"signed={str(signed).lower()}\nnotarized={str(notarized).lower()}\n"
    print(outputs, end="")
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
            handle.write(outputs)
    return 0


def statement(status: dict) -> str:
    target = status["target"]
    if packager.system_of(target) == "macos":
        if status["notarized"]:
            return f"- `{target}`: signed with a Developer ID certificate and notarized by Apple."
        if status["signed"]:
            return f"- `{target}`: signed, **not notarized**; macOS blocks a browser download of it until you allow it."
        return (f"- `{target}`: **not signed with a Developer ID and not notarized** (ad-hoc signature only); macOS blocks a "
                "browser download of it until you allow it.")
    if status["signed"]:
        return f"- `{target}`: Authenticode signed."
    return f"- `{target}`: **not signed**; Windows SmartScreen may warn before it runs."


def asset(name: str, statuses: dict[str, dict]) -> str:
    """The line of assets.txt for one published file."""
    parsed = packager.parse_name(name)
    status = statuses.get(parsed[1]) if parsed else None
    if status is None or (status["signed"] and (status["notarized"] or packager.system_of(parsed[1]) != "macos")):
        return name
    return f"{name}#{name} ({'not notarized' if status['signed'] else 'not signed'})"


def assemble(args) -> int:
    statuses = {}
    for path in sorted(args.signed.rglob("status-*.json")):
        status = json.loads(path.read_text())
        statuses[status["target"]] = (status, path.parent)
    if sorted(statuses) != sorted(SIGNED_TARGETS):
        raise SystemExit(f"signing results are for {sorted(statuses)}, expected {sorted(SIGNED_TARGETS)}")
    out = args.out / "ish"
    shutil.copytree(args.prepared, out)
    for target, (status, folder) in statuses.items():
        if not status["signed"]:
            continue
        replaced = sorted(out.glob(f"ish-*-{target}{packager.suffix_of(target)}*"))
        if len(replaced) != 2:
            raise SystemExit(f"{target}: the prepared release holds {[p.name for p in replaced]}")
        for old in replaced:
            shutil.copyfile(folder / old.name, old)
    archives = sorted(p for p in out.iterdir() if not p.name.endswith(".sha256"))
    targets = sorted(parsed[1] for p in archives if (parsed := packager.parse_name(p.name)))
    if targets != sorted(packager.TARGETS) or len(archives) != len(targets):
        raise SystemExit(f"the release set is {[p.name for p in archives]}, expected one archive per target of {packager.TARGETS}")
    for archive in archives:
        problems, _ = packager.verify(archive)
        if problems:
            raise SystemExit("\n".join(problems))
    results = [statuses[target][0] for target in sorted(statuses)]
    (args.out / "signing.json").write_text(json.dumps(results, indent=2) + "\n")
    notes = "## Signing of the `ish` binaries\n\n" + "\n".join(statement(status) for status in results)
    notes += "\n\nThe Linux binaries are not signed. Every archive has a `.sha256` file.\n"
    (args.out / "notes.md").write_text(notes)
    by_target = {status["target"]: status for status in results}
    (args.out / "assets.txt").write_text("".join(asset(path.name, by_target) + "\n" for path in sorted(out.iterdir())))
    print(notes)
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    signing = commands.add_parser("sign")
    signing.add_argument("--binary", required=True, type=pathlib.Path)
    signing.add_argument("--target", required=True, choices=SIGNED_TARGETS)
    signing.add_argument("--self-test", action="store_true")
    signing.set_defaults(run=sign)
    together = commands.add_parser("assemble")
    together.add_argument("--prepared", required=True, type=pathlib.Path)
    together.add_argument("--signed", required=True, type=pathlib.Path)
    together.add_argument("--out", required=True, type=pathlib.Path)
    together.set_defaults(run=assemble)
    args = parser.parse_args(argv)
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main())
