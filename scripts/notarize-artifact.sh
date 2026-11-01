#!/usr/bin/env bash
# Called only by explicit distribution mode; credentials remain in the CI keychain.
set -euo pipefail
ARTIFACT="$1"
node "$(dirname "$0")/validate-release.mjs"
[ "${ARYA_DISTRIBUTION:-0}" = 1 ] || { echo 'Notarization requires distribution mode' >&2; exit 2; }
SUBMISSION="$ARTIFACT"
if [[ "$ARTIFACT" = *.app ]]; then
  SUBMISSION="$(mktemp -d "$(dirname "$ARTIFACT")/notary.XXXXXX")/app.zip"
  ditto -c -k --keepParent "$ARTIFACT" "$SUBMISSION"
fi
xcrun notarytool submit "$SUBMISSION" --keychain-profile "$ARYA_NOTARY_PROFILE" --keychain "$ARYA_SIGNING_KEYCHAIN" --wait --timeout 30m --output-format json > "$ARTIFACT.notary.json"
python3 - "$ARTIFACT.notary.json" <<'PY'
import json, sys
if json.load(open(sys.argv[1]))['status'] != 'Accepted':
    raise SystemExit('Notarization was not accepted; refusing distribution')
PY
xcrun stapler staple "$ARTIFACT"
xcrun stapler validate "$ARTIFACT"
if [[ "$ARTIFACT" = *.app ]]; then
  codesign --verify --deep --strict "$ARTIFACT"
  spctl --assess --type execute "$ARTIFACT"
else
  codesign --verify "$ARTIFACT"
  spctl --assess --type open --context context:primary-signature "$ARTIFACT"
fi
