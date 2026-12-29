#!/bin/sh
# Плагин для Станций: jarvis-plugin-arm64.zip, jarvis-plugin-armv7.zip и jarvis-plugin-android-arm64.zip.
set -eu
cd "$(dirname "$0")"
OUT="$PWD/dist"
TOOLS="$PWD/target/zig-tools"
arches=${PLUGIN_ARCHES:-arm64 armv7 android-arm64}
mkdir -p "$OUT" "$TOOLS"
rm -f "$OUT/SHA256SUMS"
if [ "${arches#*android-arm64}" != "$arches" ]; then
    : "${ANDROID_NDK_HOME:=${ANDROID_NDK_ROOT:-}}"
    if [ -z "${ANDROID_NDK_HOME:-}" ]; then
        ANDROID_NDK_HOME=$(ls -d /usr/local/lib/android/sdk/ndk/* 2>/dev/null | sort -V | tail -n 1)
    fi
    test -n "$ANDROID_NDK_HOME" || { echo "android-arm64 требует ANDROID_NDK_HOME (NDK r25+)" >&2; exit 1; }
    ndk_bin=$(ls -d "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin 2>/dev/null | head -n 1)
    test -x "$ndk_bin/aarch64-linux-android23-clang" || { echo "NDK clang не найден в $ANDROID_NDK_HOME" >&2; exit 1; }
fi
need_zig=0
case " $arches " in *" arm64 "*|*" armv7 "*) need_zig=1 ;; esac
if [ "$need_zig" = 1 ]; then
: "${ZIG:=zig}"
ZIG=$(command -v "$ZIG")
export ZIG
cat > "$TOOLS/cc" <<'EOF'
#!/bin/sh
original=$#
while [ "$original" -gt 0 ]; do
    case "$1" in
        --target=*|-Wl,--fix-cortex-a53-843419) ;;
        *) set -- "$@" "$1" ;;
    esac
    shift
    original=$((original - 1))
done
exec zig cc -target "$JARVIS_ZIG_TARGET" "$@"
EOF
cat > "$TOOLS/ar" <<'EOF'
#!/bin/sh
exec zig ar "$@"
EOF
chmod +x "$TOOLS/cc" "$TOOLS/ar"
fi
for arch in $arches; do
    case "$arch" in
        arm64)
            target=aarch64-unknown-linux-musl
            export JARVIS_ZIG_TARGET=aarch64-linux-musl
            ;;
        armv7)
            target=armv7-unknown-linux-musleabihf
            export JARVIS_ZIG_TARGET=arm-linux-musleabihf
            ;;
        android-arm64)
            target=aarch64-linux-android
            rustup target list --installed | grep -qx "$target" || rustup target add "$target"
            ;;
        *) echo "Unknown arch: $arch" >&2; exit 1 ;;
    esac
    env_target=$(printf '%s' "$target" | tr - _)
    if [ "$arch" = android-arm64 ]; then
        export "CC_$env_target=$ndk_bin/aarch64-linux-android23-clang" "AR_$env_target=$ndk_bin/llvm-ar"
        export "CARGO_TARGET_$(printf '%s' "$env_target" | tr a-z A-Z)_LINKER=$ndk_bin/aarch64-linux-android23-clang"
        export "CMAKE_GENERATOR_$env_target=Ninja"
        export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" ANDROID_PLATFORM=android-23
    else
        export "CC_$env_target=$TOOLS/cc" "AR_$env_target=$TOOLS/ar"
    fi
    cargo build --locked --release --target "$target" -p plugin
    stage="$TOOLS/pkg-$arch"
    rm -rf "$stage"
    mkdir -p "$stage"
    cp "target/$target/release/plugin" "$stage/plugin"
    chmod 700 "$stage/plugin"
    sed "s/\"arch\": *\"arm64\"/\"arch\": \"$arch\"/" plugin.json > "$stage/plugin.json"
    grep -q "\"arch\": \"$arch\"" "$stage/plugin.json"
    zip_path="$OUT/jarvis-plugin-$arch.zip"
    rm -f "$zip_path"
    (cd "$stage" && zip -q "$zip_path" plugin plugin.json)
    echo "Built $zip_path"
done
(cd "$OUT" && sha256sum jarvis-plugin-*.zip > SHA256SUMS)
