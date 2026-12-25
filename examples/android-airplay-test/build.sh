#!/usr/bin/env bash
# Builds the AirPlay test APK without Gradle.
# Needs: ANDROID_HOME (platform 35, build-tools 35.0.0), ANDROID_NDK (r28+), cargo, a JDK 17+, ffmpeg.
# Usage: ./build.sh [ABI]...   (default: arm64-v8a armeabi-v7a; x86_64 is for the emulator)
set -euo pipefail
cd "$(dirname "$0")"
abis=("$@")
[ $# -gt 0 ] || abis=(arm64-v8a armeabi-v7a)
tools="$ANDROID_HOME/build-tools/35.0.0"
platform="$ANDROID_HOME/platforms/android-35/android.jar"
bin="$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
out="$PWD/build"
rm -rf "$out/apk"
mkdir -p "$out/apk/classes" "$out/clip"

# Moving picture and clock, white flash and beep together every second. 8 s are a whole number of
# frames for both 30 fps video (240) and 48 kHz AAC (375, one added by the encoder): no drift.
if [ ! -f "$out/clip/clip.aac" ]; then
  ffmpeg -v error -y -f lavfi -i "testsrc2=s=1920x1080:r=30" -t 8 \
    -vf "drawbox=x=560:y=340:w=800:h=400:color=white:t=fill:enable='lt(mod(t,1),0.1)'" \
    -c:v libx264 -preset slow -profile:v high -level 4.0 -pix_fmt yuv420p -b:v 4M -maxrate 5M \
    -bufsize 5M -bf 0 -g 30 -keyint_min 30 -sc_threshold 0 -x264-params aud=1 -f h264 "$out/clip/clip.h264"
  ffmpeg -v error -y -f lavfi \
    -i "aevalsrc='if(lt(mod(t,1),0.1),0.5*sin(2*PI*1000*t),0)':s=48000:c=mono" \
    -frames:a 374 -ac 2 -c:a aac -b:a 128k -f adts "$out/clip/clip.aac"
fi

for abi in "${abis[@]}"; do
  case "$abi" in
    arm64-v8a) target=aarch64-linux-android; clang=$target ;;
    armeabi-v7a) target=armv7-linux-androideabi; clang=armv7a-linux-androideabi ;;
    x86_64) target=x86_64-linux-android; clang=$target ;;
    *) echo "ABI non prevista: $abi" >&2; exit 1 ;;
  esac
  name="${target//-/_}"
  env "CC_$name=$bin/${clang}29-clang" "AR_$name=$bin/llvm-ar" \
    "CARGO_TARGET_${name^^}_LINKER=$bin/${clang}29-clang" \
    cargo build --release --locked --manifest-path native/Cargo.toml \
    --target "$target" --target-dir "$out/cargo"
  mkdir -p "$out/apk/root/lib/$abi"
  cp "$out/cargo/$target/release/libairplaytest.so" "$out/apk/root/lib/$abi/"
done

"$tools/aapt2" compile --dir app/res -o "$out/apk/res.zip"
"$tools/aapt2" link -I "$platform" --manifest app/AndroidManifest.xml -A "$out/clip" \
  -o "$out/apk/base.apk" "$out/apk/res.zip"
javac --release 17 -Xlint:-options -cp "$platform" -d "$out/apk/classes" \
  $(find app/java -name '*.java')
"$tools/d8" --release --min-api 29 --lib "$platform" --output "$out/apk/root" \
  $(find "$out/apk/classes" -name '*.class')
(cd "$out/apk/root" && zip -qr ../base.apk .)

"$tools/zipalign" -f -P 16 4 "$out/apk/base.apk" "$out/apk/aligned.apk"
key="$out/debug.keystore"
if [ ! -f "$key" ]; then
  keytool -genkeypair -keystore "$key" -storepass android -alias debug -dname "CN=Android Debug" \
    -keyalg RSA -keysize 2048 -validity 10000 >/dev/null 2>&1
fi
"$tools/apksigner" sign --ks "$key" --ks-pass pass:android \
  --out "$out/unycast-prova-airplay.apk" "$out/apk/aligned.apk"
"$tools/apksigner" verify "$out/unycast-prova-airplay.apk"
ls -l "$out/unycast-prova-airplay.apk"
