#!/usr/bin/env bash
# Build a fresh self-contained macOS app, smoke-test it, then create a DMG.
# Defaults to local ad-hoc signing. Distribution signing/notarization requires
# separately authorized credentials; this script never discovers or imports keys.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
node scripts/validate-release.mjs
CHANNEL="${1:-stable}"
case "$CHANNEL" in stable|rc) ;; *) echo "Usage: $0 [stable|rc]" >&2; exit 2;; esac
[ "$(uname -s)" = Darwin ] || { echo "macOS is required" >&2; exit 2; }
mkdir -p "$ROOT/src-tauri/target"
# Every package gets a fresh target: old .app contents can never be reused.
PACKAGE_TARGET="$(mktemp -d "$ROOT/src-tauri/target/package.XXXXXX")"
export CARGO_TARGET_DIR="$PACKAGE_TARGET"
if [ "$(xcrun --sdk macosx --show-sdk-version)" = "27.0" ]; then
  PACKAGE_SDK="$(find /Library/Developer/CommandLineTools/SDKs -maxdepth 1 -name 'MacOSX2*.sdk' ! -name 'MacOSX27*.sdk' | sort -V | tail -1)"
  [ -z "$PACKAGE_SDK" ] || export SDKROOT="$PACKAGE_SDK"
fi
pnpm --filter arya-sidecar build
if [ "$CHANNEL" = rc ]; then node scripts/prepare-runtime.mjs --rc; else node scripts/prepare-runtime.mjs; fi
pnpm tauri build --bundles app --config "$ROOT/.buildtmp/package.conf.json"
if [ "$CHANNEL" = rc ]; then APP_NAME="Arya RC"; else APP_NAME="Arya"; fi
APP="$PACKAGE_TARGET/release/bundle/macos/$APP_NAME.app"
node scripts/build-sbom.mjs "$APP/Contents/Resources/sbom.cdx.json"
# Prefer a stable signing identity so macOS Accessibility and Input Monitoring
# grants survive rebuilds. scripts/create-signing-cert.sh creates the local
# certificate; an ad-hoc signature anchors the designated requirement to the
# binary's cdhash, which changes on every build and silently revokes the
# grants. Distribution always uses a Developer ID identity.
#
# Only a *trusted* identity is eligible. macOS matches a privacy grant against
# the app's validated code requirement, so an untrusted certificate produces an
# app that can never insert text while System Settings still lists it as
# granted. `find-identity -v` prints only the identities that validate.
valid_identities() {
  /usr/bin/security find-identity -p codesigning -v 2>/dev/null \
    | sed -n 's/.*"\(.*\)"/\1/p'
}
if [ -z "${ARYA_SIGNING_IDENTITY:-}" ] && [ "${ARYA_DISTRIBUTION:-0}" != 1 ]; then
  while IFS= read -r identity; do
    case "$identity" in
      "Arya Local Signing") export ARYA_SIGNING_IDENTITY="$identity"; break ;;
    esac
  done < <(valid_identities)
  if [ -z "${ARYA_SIGNING_IDENTITY:-}" ]; then
    while IFS= read -r identity; do
      case "$identity" in
        "Apple Development:"*) export ARYA_SIGNING_IDENTITY="$identity"; break ;;
      esac
    done < <(valid_identities)
  fi
fi
python3 scripts/finalize-macos-bundle.py "$APP" "$PACKAGE_TARGET/release" "$ROOT/src-tauri/entitlements.plist"
node scripts/smoke-bundle.mjs "$APP"
if [ "${ARYA_DISTRIBUTION:-0}" = 1 ]; then
  bash scripts/notarize-artifact.sh "$APP"
fi
VERSION="$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$APP/Contents/Info.plist")"
DMG_DIR="$PACKAGE_TARGET/release/bundle/dmg"
mkdir -p "$DMG_DIR"
STAGE="$(mktemp -d "$PACKAGE_TARGET/dmg-stage.XXXXXX")"
ditto "$APP" "$STAGE/$APP_NAME.app"
ln -s /Applications "$STAGE/Applications"
DMG="$DMG_DIR/${APP_NAME}_${VERSION}_$(uname -m).dmg"
hdiutil create -volname "$APP_NAME $VERSION" -srcfolder "$STAGE" -format UDZO "$DMG" >/dev/null
if [ "${ARYA_DISTRIBUTION:-0}" = 1 ]; then
  codesign --force --sign "$ARYA_SIGNING_IDENTITY" --keychain "$ARYA_SIGNING_KEYCHAIN" --timestamp "$DMG"
  bash scripts/notarize-artifact.sh "$DMG"
fi
(cd "$DMG_DIR" && shasum -a 256 "$(basename "$DMG")") > "$DMG.sha256"
if [ -n "${GITHUB_OUTPUT:-}" ]; then
  printf 'dmg=%s\nchecksum=%s\nversion=%s\n' "$DMG" "$DMG.sha256" "$VERSION" >> "$GITHUB_OUTPUT"
fi
printf 'Verified app: %s\nDMG: %s\n' "$APP" "$DMG"
case "${ARYA_SIGNING_IDENTITY:--}" in
  -)
    printf '%s\n' 'Note: This app is ad-hoc signed. Rebuilding can invalidate macOS Accessibility and Input Monitoring grants. Regrant access to this exact app in System Settings before testing global hotkeys, then keep the bundle unchanged.'
    ;;
  "Arya Local Signing")
    printf '%s\n' 'Note: Signed with the local certificate. Accessibility and Input Monitoring grants survive rebuilds; grant access once after the first local-signed build.'
    ;;
  "Apple Development:"*)
    printf '%s\n' 'Note: Signed with the Apple Development certificate. macOS trusts it, so Accessibility and Input Monitoring grants are honoured and survive rebuilds; grant access once for this build.'
    ;;
esac
