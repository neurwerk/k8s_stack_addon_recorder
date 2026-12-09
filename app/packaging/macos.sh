#!/bin/bash
set -euo pipefail
export MACOSX_DEPLOYMENT_TARGET=14.2
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
bundle="$root/image/neurwerk.record.app"
contents="$bundle/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources" dist
for arch in aarch64 x86_64; do
  target="$arch-apple-darwin"
  rustup target add "$target"
  cargo build --locked --release --no-default-features --target "$target"
done
lipo -create target/{aarch64,x86_64}-apple-darwin/release/neurwerk-record -output "$contents/MacOS/neurwerk-record"
lipo "$contents/MacOS/neurwerk-record" -verify_arch arm64 x86_64
cp macos/Info.plist "$contents/Info.plist"
cp icons/Recorder.icns "$contents/Resources/Recorder.icns"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$contents/Info.plist"
python3 packaging/notices.py aarch64-apple-darwin "$contents/Resources/Third Party Notices.txt"
ln -s /Applications "$root/image/Applications"
dmg="dist/neurwerk-record-$VERSION-macos-universal.dmg"

if [[ "$SIGNED" == true ]]; then
  : "${APPLE_CERTIFICATE:?}" "${APPLE_CERTIFICATE_PASSWORD:?}" "${APPLE_API_KEY:?}" "${APPLE_KEY_ID:?}" "${APPLE_ISSUER_ID:?}"
  keychain="$root/release.keychain-db"
  password=$(openssl rand -hex 32)
  security create-keychain -p "$password" "$keychain"
  security unlock-keychain -p "$password" "$keychain"
  printf '%s' "$APPLE_CERTIFICATE" | base64 -D > "$root/cert.p12"
  security import "$root/cert.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
  identity=$(security find-identity -v -p codesigning "$keychain" | awk '/"Developer ID Application:/ {print $2}')
  [[ "$identity" =~ ^[[:xdigit:]]{40}$ ]]
  codesign --force --keychain "$keychain" --sign "$identity" --timestamp --options runtime \
    --entitlements packaging/audio.entitlements "$bundle"
else
  # Apple Silicon requires an ad-hoc signature even for a testing candidate.
  codesign --force --sign - "$bundle"
  dmg="${dmg%.dmg}-unsigned.dmg"
fi
codesign --verify --deep --strict "$bundle"
hdiutil create -fs HFS+ -format UDZO -volname neurwerk.record -srcfolder "$root/image" "$dmg"
if [[ "$SIGNED" == true ]]; then
  codesign --force --keychain "$keychain" --sign "$identity" --timestamp "$dmg"
  printf '%s' "$APPLE_API_KEY" > "$root/key.p8"
  xcrun notarytool submit "$dmg" --key "$root/key.p8" --key-id "$APPLE_KEY_ID" \
    --issuer "$APPLE_ISSUER_ID" --wait --output-format json > "$root/notary.json"
  jq -e '.status == "Accepted"' "$root/notary.json"
  xcrun stapler staple "$dmg"
  xcrun stapler validate "$dmg"
  hdiutil attach -readonly -nobrowse -mountpoint "$root/mounted" "$dmg"
  spctl --assess --type execute "$root/mounted/neurwerk.record.app"
  hdiutil detach "$root/mounted"
fi
