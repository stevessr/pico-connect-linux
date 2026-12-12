#!/usr/bin/env bash
# Patch a locally signed 10.6.x companion build, not the platform-signed system app.
set -euo pipefail
if [[ $# != 2 ]]; then
    echo "Usage: APKTOOL_JAR=/path/to/apktool.jar $0 companion.apk signing.keystore" >&2
    exit 2
fi
apk=$(realpath -e "$1")
key=$(realpath -e "$2")
apktool=$(realpath -e "${APKTOOL_JAR:?Set APKTOOL_JAR to apktool 2.11.1}")
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-"$HOME/Android/Sdk"}}
tools=$(find "$sdk/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -1)
jar="$sdk/platforms/android-34/android.jar"
cd "$(dirname "$0")"
out="$(cd .. && pwd)/target/headset-keyboard"
mkdir -p "$out"
tmp=$(mktemp -d "$out/build.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

package=$("$tools/aapt" dump badging "$apk" | sed -n '1p')
if [[ "$package" != *"name='com.picovr.picostreamassistant."* ||
      ! "$package" =~ versionName=\'10\.6\.[67]([^0-9]|$) ]]; then
    echo "Expected a separately packaged PICO Connect 10.6.6/10.6.7 companion, got: $package" >&2
    exit 1
fi
signer() {
    "$tools/apksigner" verify --print-certs "$1" | sed -n 's/^.* certificate SHA-256 digest: //p' | sort -u
}
original=$(signer "$apk")

javac --release 8 -d "$tmp/stubs" stubs/PssAPi.java
javac --release 8 -cp "$jar:$tmp/stubs" -d "$tmp/classes" src/*.java
javac --release 8 -cp "$tmp/classes" -d "$tmp/tests" test/*.java
java -ea -cp "$tmp/classes:$tmp/tests" org.picoconnectlinux.keyboard.DesktopKeysTest
"$tools/d8" --min-api 29 --lib "$jar" --classpath "$tmp/stubs" \
    --output "$tmp" "$tmp"/classes/org/picoconnectlinux/keyboard/*.class

# Without resource decoding, apktool otherwise defaults to DEX 035, which
# cannot represent the client's private interface methods. Keep DEX 039.
java -jar "$apktool" d -r -api 29 -o "$tmp/app" "$apk"
view=com/picovr/picostreamassistant/ui/custom/DesktopGLSurfaceView.smali
api=com/picoxr/streaming/picoconnecthmd/PssAPi.smali
cd "$tmp/app"
grep -Fqx '.method public static sendInputDeviceEvent(Ljava/lang/String;)I' smali*/"$api"
grep -Fqx '.super Landroid/opengl/GLSurfaceView;' smali*/"$view"
if grep -Eq '^\.method .* (onKeyPreIme|dispatchKeyEventPreIme)\(' smali*/"$view"; then
    echo 'This client already handles pre-IME keys; inspect it before patching.' >&2
    exit 1
fi
# Only change the desktop view's superclass, constructor and super calls.
sed -i -E '/^\.super |invoke-(direct|super)\b/s@Landroid/opengl/GLSurfaceView;@Lorg/picoconnectlinux/keyboard/KeyboardSurface;@g' smali*/"$view"
grep -Fq 'Lorg/picoconnectlinux/keyboard/KeyboardSurface;-><init>(' smali*/"$view"
java -jar "$apktool" b -api 29 -o "$tmp/app.apk" .
index=2
while [[ -d smali_classes$index ]]; do ((index++)); done
cd "$tmp"
mv classes.dex "classes$index.dex"
zip -q app.apk "classes$index.dex"
"$tools/zipalign" -p 4 app.apk aligned.apk
"$tools/apksigner" sign --ks "$key" --out signed.apk aligned.apk
if [[ -z "$original" || $(signer signed.apk) != "$original" ]]; then
    echo 'Signing certificate does not match the input APK.' >&2
    exit 1
fi
mv signed.apk "$out/pico-connect-keyboard.apk"
echo "$out/pico-connect-keyboard.apk"
