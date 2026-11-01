#!/usr/bin/env python3
"""Make a freshly built macOS bundle self-contained and verify its provenance."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys

app, release, entitlements = map(lambda value: Path(value).resolve(), sys.argv[1:4])
identity = os.environ.get("ARYA_SIGNING_IDENTITY", "-")
# A self-signed local certificate produces a designated requirement anchored to
# the certificate ("identifier ... and certificate leaf = H"..."), which stays
# stable across rebuilds. An ad-hoc signature anchors to the binary's cdhash
# instead, so every rebuild silently revokes the macOS Accessibility and Input
# Monitoring grants. See scripts/create-signing-cert.sh.
LOCAL_SIGNING_IDENTITY = "Arya Local Signing"
local_signing = identity == LOCAL_SIGNING_IDENTITY
if identity != "-" and not local_signing and not identity.startswith("Developer ID Application: "):
    raise SystemExit(
        "Signing requires a Developer ID Application identity or the local signing certificate"
    )
if os.environ.get("ARYA_DISTRIBUTION") == "1" and not identity.startswith("Developer ID Application: "):
    raise SystemExit("Distribution requires an explicit Developer ID Application identity")


def identity_is_trusted(identity: str) -> bool:
    """Whether macOS considers `identity` a valid code-signing identity.

    `security find-identity -v` lists only identities whose certificate
    validates against a trusted anchor. An untrusted certificate can still
    sign — `codesign` does not care — but macOS's privacy subsystem refuses
    to match a permission grant to it, because TCC compares the app's
    *validated* code requirement. The result is an app that can never insert
    text, while System Settings cheerfully lists it as granted.

    Shipping an untrusted identity is therefore worse than shipping ad-hoc:
    ad-hoc at least fails loudly in the signature, and this fails silently in
    the permission.
    """
    try:
        # Resolved through PATH so the packaging guard can be exercised
        # hermetically in tests without touching the real keychain.
        output = subprocess.check_output(
            ["security", "find-identity", "-p", "codesigning", "-v"],
            text=True,
            stderr=subprocess.DEVNULL,
        )
    except (OSError, subprocess.CalledProcessError):
        return False
    # `find-identity -v` prints only the valid identities on current macOS.
    # Older output also lists a "Matching identities" section that includes
    # untrusted certificates, followed by "Valid identities only" — so when
    # that marker is present, only the section after it counts.
    marker = "Valid identities only"
    valid = output.split(marker, 1)[1] if marker in output else output
    return f'"{identity}"' in valid


if identity != "-" and not identity_is_trusted(identity):
    raise SystemExit(
        f"Signing identity {identity!r} is not trusted by macOS.\n"
        "A privacy grant (Accessibility, Input Monitoring) is matched against the app's\n"
        "validated code requirement, so an untrusted certificate produces an app that\n"
        "can never insert text — while System Settings still shows it as granted.\n"
        "Trust the certificate (scripts/create-signing-cert.sh does this for the local\n"
        "certificate), or sign with a Developer ID / Apple Development identity."
    )


def signing_flags():
    """codesign flags for the selected identity.

    A self-signed certificate cannot be notarized and gains nothing from an
    Apple timestamp, which would also make the build depend on network access.
    The designated requirement is identical with or without the timestamp.
    """
    if identity == "-":
        return []
    if local_signing:
        return ["--options", "runtime"]
    if identity.startswith("Developer ID Application: "):
        return ["--options", "runtime", "--timestamp"]
    # An Apple Development certificate is trusted by macOS, so TCC honours a
    # grant to it, but it is not distributable and a timestamp buys nothing
    # for a local build.
    return ["--options", "runtime"]
contents = app / "Contents"
main = contents / "MacOS/arya"
frameworks = contents / "Frameworks"
resources = contents / "Resources"
frameworks.mkdir(exist_ok=True)

def run(*args):
    return subprocess.check_output([str(arg) for arg in args], text=True).strip()

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

if sha(main) != sha(release / "arya"):
    raise SystemExit("Bundle executable differs from the current release binary; refusing stale packaging")
build = json.loads((resources / "build.json").read_text())
with (contents / "Info.plist").open("rb") as stream:
    info = plistlib.load(stream)
if info["CFBundleShortVersionString"] != build["version"]:
    raise SystemExit("Bundle version does not match the build manifest")
if sha(resources / "agent/index.mjs") != build["sidecarSha256"]:
    raise SystemExit("Bundled sidecar hash mismatch")
build["compiledExecutableSha256"] = sha(release / "arya")
architecture = run("/usr/bin/lipo", "-archs", main)
if architecture not in ("arm64", "x86_64"):
    raise SystemExit("Expected one supported architecture in the main executable")

queue = [main, resources / "runtime/node"]
visited = set()
while queue:
    binary = queue.pop()
    if binary in visited:
        continue
    visited.add(binary)
    dependencies = [line.strip().split(" (", 1)[0] for line in run("/usr/bin/otool", "-L", binary).splitlines()[1:]]
    needs_frameworks = False
    for dependency in dependencies:
        if dependency.startswith(("/usr/lib/", "/System/Library/")):
            continue
        name = Path(dependency).name
        if binary.parent == frameworks and name == binary.name:
            continue  # dylib install ID
        needs_frameworks = True
        destination = frameworks / name
        if not destination.is_file():
            source = Path(dependency) if dependency.startswith("/") else release / name
            if not source.is_file():
                candidates = list(release.rglob(name))
                source = next((p for p in candidates if p.is_file() and app not in p.parents), source)
            if not source.is_file():
                raise SystemExit(f"Unresolved native dependency: {name}")
            source_architectures = run("/usr/bin/lipo", "-archs", source).split()
            if architecture not in source_architectures:
                raise SystemExit(f"Native dependency architecture mismatch: {name}")
            if len(source_architectures) > 1:
                run("/usr/bin/lipo", source, "-thin", architecture, "-output", destination)
            else:
                shutil.copy2(source, destination)
            run("/usr/bin/install_name_tool", "-id", f"@rpath/{name}", destination)
        if dependency != f"@rpath/{name}":
            run("/usr/bin/install_name_tool", "-change", dependency, f"@rpath/{name}", binary)
        queue.append(destination)
    # Remove build-machine rpaths; only the app's own Frameworks are needed.
    lines = run("/usr/bin/otool", "-l", binary).splitlines()
    rpaths = []
    for i, line in enumerate(lines):
        if "cmd LC_RPATH" in line:
            rpaths.append(lines[i + 2].strip().removeprefix("path ").split(" (offset", 1)[0])
    desired = "@loader_path/" + os.path.relpath(frameworks, binary.parent)
    for path in set(rpaths):
        if not needs_frameworks or path != desired:
            run("/usr/bin/install_name_tool", "-delete_rpath", path, binary)
    if needs_frameworks and desired not in rpaths:
        run("/usr/bin/install_name_tool", "-add_rpath", desired, binary)

signing_keychain = os.environ.get("ARYA_SIGNING_KEYCHAIN")
keychain_args = ["--keychain", signing_keychain] if signing_keychain else []
# Sign inside-out; never use --deep to mask unsigned nested executables.
for binary in sorted(visited - {main}):
    args = ["/usr/bin/codesign", "--force", "--sign", identity, *keychain_args]
    if binary.name == "node":
        args.extend(["--entitlements", str(entitlements)])
    args.extend(signing_flags())
    run(*args, binary)
build["relocatedExecutableBeforeSigningSha256"] = sha(main)
build["runtimeSha256"] = sha(resources / "runtime/node")
sbom_path = resources / "sbom.cdx.json"
sbom = json.loads(sbom_path.read_text())
for binary in sorted(visited - {main}):
    sbom["components"].append({"type": "file", "name": str(binary.relative_to(contents)),
                               "hashes": [{"alg": "SHA-256", "content": sha(binary)}]})
sbom_path.write_text(json.dumps(sbom, indent=2) + "\n")
(resources / "build.json").write_text(json.dumps(build, indent=2) + "\n")
args = ["/usr/bin/codesign", "--force", "--sign", identity, *keychain_args, "--identifier", info["CFBundleIdentifier"], "--entitlements", str(entitlements)]
args.extend(signing_flags())
run(*args, app)
run("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
print(f"Verified current executable, resources, {len(visited)} Mach-O objects and bundle signature.")
