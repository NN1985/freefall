#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

if (($# != 1)); then
  echo "Usage: $0 MAJOR.MINOR.PATCH" >&2
  exit 2
fi

version="${1#v}"
base_version="${version%%-*}"
version_code="$(scripts/android/version-code.sh "$base_version")"

required=(
  ANDROID_KEYSTORE_FILE
  ANDROID_KEYSTORE_PASSWORD
  ANDROID_KEY_ALIAS
  ANDROID_KEY_PASSWORD
)
for variable in "${required[@]}"; do
  if [[ -z "${!variable:-}" ]]; then
    echo "Signed release builds require $variable" >&2
    exit 1
  fi
done
if [[ ! -f "$ANDROID_KEYSTORE_FILE" ]]; then
  echo "Keystore does not exist: $ANDROID_KEYSTORE_FILE" >&2
  exit 1
fi

export FREEFALL_VERSION_NAME="$version"
export FREEFALL_VERSION_CODE="$version_code"

(
  cd android
  ./gradlew --no-daemon ktlintCheck :app:lintRelease :app:testDebugUnitTest :app:assembleRelease \
    :wear:lintRelease :wear:assembleRelease
)

apk="android/app/build/outputs/apk/release/app-release.apk"
wear_apk="android/wear/build/outputs/apk/release/wear-release.apk"

sdk_tool() {
  local tool="$1"
  if command -v "$tool" >/dev/null 2>&1; then
    command -v "$tool"
  else
    local candidates
    shopt -s nullglob
    candidates=("${ANDROID_HOME:-/nonexistent}"/build-tools/*/"$tool")
    shopt -u nullglob
    if ((${#candidates[@]} == 0)); then
      echo "$tool is required to verify the release" >&2
      return 1
    fi
    printf '%s\n' "${candidates[-1]}"
  fi
}

apksigner_bin="$(sdk_tool apksigner)"
aapt_bin="$(sdk_tool aapt)"
expected_certificate="$(keytool -exportcert -keystore "$ANDROID_KEYSTORE_FILE" \
  -alias "$ANDROID_KEY_ALIAS" -storepass:env ANDROID_KEYSTORE_PASSWORD | sha256sum | cut -d' ' -f1)"

# Wear OS connects the two apps only when their package name and certificate match.
for candidate in "$apk" "$wear_apk"; do
  python3 scripts/android/verify-release-apk.py "$apksigner_bin" "$aapt_bin" \
    "$version" "$version_code" "$expected_certificate" "$candidate"
done

# Tripwire: WebRTC's native library resolves these Java classes by name through JNI.
for required_class in org/webrtc/PeerConnectionFactory org/webrtc/audio/JavaAudioDeviceModule; do
  if ! grep -qaF "L${required_class};" < <(unzip -p "$apk" 'classes*.dex'); then
    echo "Release APK is missing $required_class; check android/app/proguard-rules.pro" >&2
    exit 1
  fi
done

mkdir -p dist
cp "$apk" dist/freefall.apk
cp "$wear_apk" dist/freefall-wear.apk
echo "Built dist/freefall.apk and dist/freefall-wear.apk ($version, versionCode $version_code)"
