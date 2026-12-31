#!/usr/bin/env bash
# Builds a signed Android APK for EffectCraft using the Android SDK/NDK directly
# (no Gradle required).
#
#   tools/android/build-apk.sh                 # arm64-v8a release APK (real devices)
#   tools/android/build-apk.sh --arm32         # armeabi-v7a 32-bit ARM release APK
#   tools/android/build-apk.sh --x86_64        # x86_64 APK (Android emulator)
#   tools/android/build-apk.sh --universal     # arm64-v8a + x86_64 APK
#   tools/android/build-apk.sh --unlocked      # allow Cargo.lock updates for new crates
#   tools/android/build-apk.sh --profile NAME  # override Cargo profile (default: release)
#
# Output: target/android/effectcraft-<version>-<abi>.apk
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT=$(pwd)

ABIS=("arm64-v8a")
OUT_SUFFIX="arm64-v8a"
PROFILE="release"
LOCKED="--locked"
WITH_JAVA=1

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arm64)
            ABIS=("arm64-v8a")
            OUT_SUFFIX="arm64-v8a"
            ;;
        --arm32|--armeabi-v7a)
            ABIS=("armeabi-v7a")
            OUT_SUFFIX="armeabi-v7a"
            ;;
        --x86_64)
            ABIS=("x86_64")
            OUT_SUFFIX="x86_64"
            ;;
        --universal)
            ABIS=("arm64-v8a" "x86_64")
            OUT_SUFFIX="universal"
            ;;
        --profile)
            shift
            PROFILE="${1:?missing profile name}"
            ;;
        --unlocked)
            LOCKED=""
            ;;
        --no-java)
            WITH_JAVA=0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
    shift
done

SDK="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Android/Sdk}}"
if [ ! -d "$SDK" ]; then
    echo "Android SDK not found at $SDK (set ANDROID_SDK_ROOT or ANDROID_HOME)" >&2
    exit 1
fi

NDK="${ANDROID_NDK_HOME:-$(ls -1d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -n 1)}"
if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
    echo "Android NDK not found under $SDK/ndk" >&2
    exit 1
fi

BUILD_TOOLS=$(ls -1d "$SDK"/build-tools/* 2>/dev/null | sort -V | tail -n 1)
if [ -z "$BUILD_TOOLS" ] || [ ! -d "$BUILD_TOOLS" ]; then
    echo "Android build-tools not found under $SDK/build-tools" >&2
    exit 1
fi

PLATFORM_DIR=$(ls -1d "$SDK"/platforms/android-* 2>/dev/null | sort -V | tail -n 1)
ANDROID_JAR="$PLATFORM_DIR/android.jar"
if [ ! -f "$ANDROID_JAR" ]; then
    echo "android.jar not found under $SDK/platforms" >&2
    exit 1
fi

HOST_TAG="linux-x86_64"
if [ "$(uname -s)" = "Darwin" ]; then
    HOST_TAG="darwin-x86_64"
fi
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/$HOST_TAG/bin"
API_LEVEL=28

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
CORE_VERSION="${VERSION%%[-+]*}"
IFS='.' read -r V_MAJ V_MIN V_PAT <<< "${CORE_VERSION:-0.27.1}"
BUILD_NUM="${ANDROID_BUILD_NUMBER:-10}"
VERSION_CODE="${ANDROID_VERSION_CODE:-$(( ${V_MAJ:-0} * 10000000 + ${V_MIN:-0} * 100000 + ${V_PAT:-0} * 1000 + ${BUILD_NUM:-10} ))}"
echo "==> EffectCraft Android version: $VERSION (versionCode=$VERSION_CODE)"

OUT="$ROOT/target/android"
STAGE="$OUT/stage-$OUT_SUFFIX"
rm -rf "$STAGE"
mkdir -p "$STAGE/res" "$STAGE/apk/lib"

for ABI in "${ABIS[@]}"; do
    case "$ABI" in
        arm64-v8a)
            RUST_TARGET="aarch64-linux-android"
            CLANG_PREFIX="aarch64-linux-android${API_LEVEL}"
            ENV_KEY="aarch64_linux_android"
            CARGO_LINKER_VAR="CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
            SYSROOT_TRIPLE="aarch64-linux-android"
            ;;
        armeabi-v7a)
            RUST_TARGET="armv7-linux-androideabi"
            CLANG_PREFIX="armv7a-linux-androideabi${API_LEVEL}"
            ENV_KEY="armv7_linux_androideabi"
            CARGO_LINKER_VAR="CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER"
            SYSROOT_TRIPLE="arm-linux-androideabi"
            ;;
        x86_64)
            RUST_TARGET="x86_64-linux-android"
            CLANG_PREFIX="x86_64-linux-android${API_LEVEL}"
            ENV_KEY="x86_64_linux_android"
            CARGO_LINKER_VAR="CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER"
            SYSROOT_TRIPLE="x86_64-linux-android"
            ;;
        *)
            echo "unsupported ABI: $ABI" >&2
            exit 2
            ;;
    esac

    rustup target add "$RUST_TARGET" >/dev/null 2>&1 || true

    echo "==> Building effectcraft-android ($ABI / $RUST_TARGET, profile=$PROFILE)"
    CC_BIN="$TOOLCHAIN/${CLANG_PREFIX}-clang"
    CXX_BIN="$TOOLCHAIN/${CLANG_PREFIX}-clang++"
    AR_BIN="$TOOLCHAIN/llvm-ar"

    # Match verified shipping ARM64 Rust+wgpu APK ELF posture (REA inspect-binary-hardening + PT_LOAD):
    # 16 KB page alignment (Android 15+), Full RELRO (BIND_NOW), and non-executable stack (NX).
    ANDROID_RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384 -C link-arg=-Wl,-z,relro,-z,now -C link-arg=-Wl,-z,noexecstack"

    env \
        "CC_${ENV_KEY}=$CC_BIN" \
        "CXX_${ENV_KEY}=$CXX_BIN" \
        "AR_${ENV_KEY}=$AR_BIN" \
        "${CARGO_LINKER_VAR}=$CC_BIN" \
        "RUSTFLAGS=$ANDROID_RUSTFLAGS" \
        cargo build -p effectcraft-android --profile "$PROFILE" $LOCKED --target "$RUST_TARGET"

    SO_SRC="$ROOT/target/$RUST_TARGET/$PROFILE/libeffectcraft_android.so"
    mkdir -p "$STAGE/apk/lib/$ABI"
    cp "$SO_SRC" "$STAGE/apk/lib/$ABI/libeffectcraft_android.so"

    if [[ "$PROFILE" == release* ]] && [ -x "$TOOLCHAIN/llvm-strip" ]; then
        "$TOOLCHAIN/llvm-strip" --strip-unneeded "$STAGE/apk/lib/$ABI/libeffectcraft_android.so"
    fi

    if "$TOOLCHAIN/llvm-readelf" -d "$STAGE/apk/lib/$ABI/libeffectcraft_android.so" | grep -q "libc++_shared.so"; then
        CXX_SHARED="$NDK/toolchains/llvm/prebuilt/$HOST_TAG/sysroot/usr/lib/$SYSROOT_TRIPLE/libc++_shared.so"
        cp "$CXX_SHARED" "$STAGE/apk/lib/$ABI/libc++_shared.so"
    fi

    # Bundle prebuilt helper executables (`libcloudflared.so`, `libeffectcraft_mcp.so`) so
    # Android extracts them into nativeLibraryDir with +x exec permission (SELinux compliant).
    PREBUILT_DIR="$ROOT/tools/android/prebuilt/$ABI"
    if [ -d "$PREBUILT_DIR" ]; then
        for helper in "$PREBUILT_DIR"/*.so; do
            if [ -f "$helper" ]; then
                echo "==> Bundling helper: $(basename "$helper")"
                cp "$helper" "$STAGE/apk/lib/$ABI/"
                chmod 755 "$STAGE/apk/lib/$ABI/$(basename "$helper")"
            fi
        done
    fi
done

if [ "$WITH_JAVA" -eq 1 ]; then
    HAS_CODE="true"
    ACTIVITY_NAME="ai.storyteller.effectcraft.android.EffectCraftActivity"
else
    HAS_CODE="false"
    ACTIVITY_NAME="android.app.NativeActivity"
fi

sed \
    -e "s/@VERSION_CODE@/$VERSION_CODE/g" \
    -e "s/@VERSION_NAME@/$VERSION/g" \
    -e "s/@HAS_CODE@/$HAS_CODE/g" \
    -e "s/@ACTIVITY_NAME@/$ACTIVITY_NAME/g" \
    "$ROOT/tools/android/AndroidManifest.xml" > "$STAGE/AndroidManifest.xml"

mkdir -p \
    "$STAGE/res/mipmap-mdpi" \
    "$STAGE/res/mipmap-hdpi" \
    "$STAGE/res/mipmap-xhdpi" \
    "$STAGE/res/mipmap-xxhdpi" \
    "$STAGE/res/mipmap-xxxhdpi"
ICON_ROOT="$ROOT/assets/app-icon/hicolor"
cp "$ICON_ROOT/48x48/apps/ai.storyteller.effectcraft.png"   "$STAGE/res/mipmap-mdpi/ic_launcher.png"
cp "$ICON_ROOT/64x64/apps/ai.storyteller.effectcraft.png"   "$STAGE/res/mipmap-hdpi/ic_launcher.png"
cp "$ICON_ROOT/128x128/apps/ai.storyteller.effectcraft.png" "$STAGE/res/mipmap-xhdpi/ic_launcher.png"
cp "$ICON_ROOT/128x128/apps/ai.storyteller.effectcraft.png" "$STAGE/res/mipmap-xxhdpi/ic_launcher.png"
cp "$ICON_ROOT/256x256/apps/ai.storyteller.effectcraft.png" "$STAGE/res/mipmap-xxxhdpi/ic_launcher.png"

echo "==> Packaging APK with aapt2"
"$BUILD_TOOLS/aapt2" compile --dir "$STAGE/res" -o "$STAGE/res.zip"
"$BUILD_TOOLS/aapt2" link \
    -o "$STAGE/unaligned.apk" \
    -I "$ANDROID_JAR" \
    --manifest "$STAGE/AndroidManifest.xml" \
    "$STAGE/res.zip"

ZIP_ENTRIES=("lib")
if [ "$WITH_JAVA" -eq 1 ]; then
    echo "==> Compiling Android Java sources -> classes.dex"
    mkdir -p "$STAGE/classes" "$STAGE/dex"
    javac \
        --release 11 \
        -classpath "$ANDROID_JAR" \
        -d "$STAGE/classes" \
        "$ROOT"/tools/android/java/ai/storyteller/effectcraft/android/*.java
    "$BUILD_TOOLS/d8" \
        --min-api "$API_LEVEL" \
        --lib "$ANDROID_JAR" \
        --output "$STAGE/dex" \
        $(find "$STAGE/classes" -name '*.class')
    cp "$STAGE/dex/classes.dex" "$STAGE/apk/classes.dex"
    ZIP_ENTRIES=("classes.dex" "lib")
fi

if command -v zip >/dev/null 2>&1; then
    (cd "$STAGE/apk" && zip -0 -q -r "$STAGE/unaligned.apk" "${ZIP_ENTRIES[@]}")
else
    python3 - "$STAGE/unaligned.apk" "$STAGE/apk" "${ZIP_ENTRIES[@]}" <<'PY'
import os, sys, zipfile
apk_path, root, targets = sys.argv[1], sys.argv[2], sys.argv[3:]
with zipfile.ZipFile(apk_path, "a", compression=zipfile.ZIP_STORED) as zf:
    for item in targets:
        full_item = os.path.join(root, item)
        if os.path.isfile(full_item):
            zf.write(full_item, item)
        else:
            for dirpath, _, filenames in os.walk(full_item):
                for name in sorted(filenames):
                    full = os.path.join(dirpath, name)
                    arc = os.path.relpath(full, root)
                    zf.write(full, arc)
PY
fi

ALIGNED_APK="$STAGE/aligned.apk"
"$BUILD_TOOLS/zipalign" -f -P 16 4 "$STAGE/unaligned.apk" "$ALIGNED_APK"

KEYSTORE="${ANDROID_KEYSTORE:-$HOME/.android/debug.keystore}"
KS_PASS="${ANDROID_KEYSTORE_PASS:-android}"
KEY_ALIAS="${ANDROID_KEY_ALIAS:-androiddebugkey}"
KEY_PASS="${ANDROID_KEY_PASS:-android}"

if [ ! -f "$KEYSTORE" ]; then
    mkdir -p "$(dirname "$KEYSTORE")"
    echo "==> Generating debug keystore at $KEYSTORE"
    keytool -genkeypair -v \
        -keystore "$KEYSTORE" \
        -storepass "$KS_PASS" \
        -alias "$KEY_ALIAS" \
        -keypass "$KEY_PASS" \
        -keyalg RSA \
        -keysize 2048 \
        -validity 10000 \
        -dname "CN=EffectCraft Debug,O=EffectCraft,C=US" >/dev/null 2>&1
fi

FINAL_APK="$OUT/effectcraft-${VERSION}-${OUT_SUFFIX}.apk"
"$BUILD_TOOLS/apksigner" sign \
    --ks "$KEYSTORE" \
    --ks-pass "pass:$KS_PASS" \
    --ks-key-alias "$KEY_ALIAS" \
    --key-pass "pass:$KEY_PASS" \
    --out "$FINAL_APK" \
    "$ALIGNED_APK"

"$BUILD_TOOLS/apksigner" verify "$FINAL_APK"
"$BUILD_TOOLS/zipalign" -c -P 16 4 "$FINAL_APK"

python3 - "$FINAL_APK" "$WITH_JAVA" <<'PY'
import struct, sys, zipfile

apk_path, with_java = sys.argv[1], sys.argv[2] == "1"
so_entries = []
has_dex = False

with open(apk_path, "rb") as f, zipfile.ZipFile(f, "r") as zf:
    for info in zf.infolist():
        name = info.filename
        is_so = name.startswith("lib/") and name.endswith(".so")
        is_dex = name == "classes.dex"
        if not (is_so or (with_java and is_dex)):
            continue
        if is_so:
            so_entries.append(name)
        if is_dex:
            has_dex = True

        f.seek(info.header_offset)
        lh = f.read(30)
        if len(lh) != 30:
            raise SystemExit(f"truncated local header for {name}")
        sig, _ver, _flag, method, _mtime, _mdate, _crc, _csize, _usize, fn_len, ex_len = struct.unpack(
            "<IHHHHHIIIHH", lh
        )
        if sig != 0x04034B50:
            raise SystemExit(f"bad local header signature for {name}: {sig:#x}")
        if info.compress_type != 0 or method != 0:
            raise SystemExit(
                f"{name} is compressed (cd={info.compress_type}, lh={method}); expected 0 (Stored)"
            )
        data_offset = info.header_offset + 30 + fn_len + ex_len
        if is_so and (data_offset % 16384) != 0:
            raise SystemExit(
                f"{name} data_offset={data_offset} is not 16 KB aligned (mod 16384 = {data_offset % 16384})"
            )
        print(
            f"    verified {name}: method=0 (Stored), data_offset={data_offset}, mod16k={data_offset % 16384}"
        )

if not so_entries:
    raise SystemExit("no lib/**/*.so entries found in APK")
if with_java and not has_dex:
    raise SystemExit("classes.dex not found in APK (WITH_JAVA=1)")
PY

echo "==> Built signed APK: $FINAL_APK"
