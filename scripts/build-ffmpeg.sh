#!/usr/bin/env bash
# Build the FFmpeg the application links against.
#
# Every release used to take whatever FFmpeg the host package manager had. That
# made two builds of one commit differ: the Arch archive linked avcodec 63
# because Arch ships FFmpeg 9, the Windows archive linked avcodec 63 through
# vcpkg's overlay, and the macOS archive linked the Homebrew bottle that happened
# to be installed -- whose own dylibs were built for whatever macOS the bottle
# targeted. Pinning the source and the configure line is what makes the runtime
# floor a property of this repository instead of of the build host.
#
# Usage:
#   scripts/build-ffmpeg.sh --target <triple> [--prefix <dir>] [--jobs <n>]
#
#   --target   Rust target triple: x86_64-unknown-linux-gnu,
#              aarch64-unknown-linux-gnu, aarch64-apple-darwin,
#              x86_64-apple-darwin
#   --prefix   Install prefix (default: .build_tmp/ffmpeg/<triple>)
#   --jobs     Parallel make jobs (default: number of CPUs)
#
#   Linux targets are native-only: each is built on a machine of that
#   architecture rather than cross-compiled.
#
# The result is a dynamic FFmpeg (`libav*.so`/`.dylib`), which is what
# `ffmpeg-sys-the-third` links unless its `static` feature is enabled. Dynamic is
# deliberate: a user can swap in their own build, and the packaging step that
# already rewrites install names keeps working.
set -euo pipefail

# macOS and Linux build FFmpeg from this tag. Windows/MSVC goes through
# ports/ffmpeg (vcpkg, 9.0.1) instead; bump both in one commit.
FFMPEG_TAG="n9.0.2"
# The tarball GitHub generates for a tag is not guaranteed to stay byte
# identical, so the commit is the identity and the tag is only a human label.
FFMPEG_COMMIT="946fcce07b6dcd0331c8cc609192aeff5e1924f8"
FFMPEG_REPO="https://github.com/FFmpeg/FFmpeg.git"

X264_COMMIT="0480cb05fa188d37ae87e8f4fd8f1aea3711f7ee"
X264_REPO="https://code.videolan.org/videolan/x264.git"

TARGET=""
PREFIX=""
JOBS=""
X264_PREFIX=""

usage() {
    # Lines 12-23 are the usage block; the paragraph after it is not help text.
    sed -n '12,23p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --target) TARGET="${2:?--target needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
        --jobs)   JOBS="${2:?--jobs needs a value}"; shift 2 ;;
        -h|--help) usage 0 ;;
        *) echo "unknown argument: $1" >&2; usage 1 ;;
    esac
done

[ -n "$TARGET" ] || { echo "--target is required" >&2; usage 1; }

# Linux builds are native-only: this recipe has no cross toolchain, so a
# --target naming another architecture would compile with the host's compiler
# and install the wrong binaries under the target's own prefix. Refused here,
# before the install cache is consulted, because a cached prefix is exactly
# how a wrong build would otherwise go unnoticed. macOS targets are exempt:
# clang there crosses between Apple architectures by design.
case "$TARGET" in
    *-linux-*)
        if [ "$(uname -s)" != "Linux" ]; then
            echo "refusing to build $TARGET on $(uname -s): Linux builds are native-only" >&2
            exit 1
        fi
        machine="$(uname -m)"
        [ "$machine" = "arm64" ] && machine="aarch64"
        if [ "${TARGET%%-*}" != "$machine" ]; then
            echo "refusing to build $TARGET on $machine: Linux builds are native-only" >&2
            exit 1
        fi
        ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="${WORK_DIR:-$ROOT/.build_tmp/ffmpeg}"
SRC="$WORK/src/$TARGET"
# Deliberately not under `build/`: packaging clears that directory, which
# would delete the FFmpeg it is about to link against.
PREFIX="${PREFIX:-$ROOT/.build_tmp/ffmpeg/$TARGET}"
X264_PREFIX="$WORK/install/$TARGET/x264"
JOBS="${JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)}"

log() { printf '>>> %s\n' "$*"; }

# The install must match this recipe as well as the target. A local prefix
# can outlive a configure change even when CI uses a new cache key.
CACHE_STAMP="$PREFIX/.freya-ffmpeg-build"
BUILD_SIGNATURE="$TARGET ${MACOSX_DEPLOYMENT_TARGET:-12.0} $(cksum < "${BASH_SOURCE[0]}")"
if [ -f "$PREFIX/lib/pkgconfig/libavcodec.pc" ] && [ -f "$CACHE_STAMP" ] \
    && [ "$(cat "$CACHE_STAMP")" = "$BUILD_SIGNATURE" ] && [ "${FORCE_REBUILD:-0}" != "1" ]; then
    log "Reusing the FFmpeg install in $PREFIX"
    echo "FFMPEG_DIR=$PREFIX"
    exit 0
fi

case "$TARGET" in
    x86_64-unknown-linux-gnu)
        FF_OS="linux"
        FF_ARCH_FLAGS=(--arch=x86_64)
        FF_EXTRA=(--enable-pthreads --enable-pic)
        ;;
    aarch64-unknown-linux-gnu)
        # `--cpu=armv8-a` rather than `--cpu=native`: the image has to run on any
        # ARMv8.0 system, and `native` would bake in the extensions of whatever
        # machine happened to build it.
        FF_OS="linux"
        FF_ARCH_FLAGS=(--arch=aarch64 --cpu=armv8-a)
        FF_EXTRA=(--enable-pthreads --enable-pic)
        ;;
    aarch64-apple-darwin|x86_64-apple-darwin)
        FF_OS="darwin"
        if [ "$TARGET" = "aarch64-apple-darwin" ]; then
            FF_ARCH_FLAGS=(--arch=arm64 --cpu=armv8-a)
            FF_CLANG_ARCH="arm64"
        else
            # Cross-compiling Intel on an arm64 runner: clang takes -arch, so no
            # separate cctools toolchain is needed, only the x86_64 nasm.
            FF_ARCH_FLAGS=(--arch=x86_64 --cpu=x86-64)
            FF_CLANG_ARCH="x86_64"
        fi
        FF_EXTRA=(
            --enable-pthreads
            --enable-videotoolbox --enable-audiotoolbox
            --enable-avfoundation --enable-appkit --enable-coreimage
            --enable-encoder=h264_videotoolbox,hevc_videotoolbox
            --install-name-dir=@rpath
        )
        ;;
    *)
        echo "unsupported --target: $TARGET" >&2
        exit 1
        ;;
esac

# Every macOS binary must agree on one deployment target, or the bundle's
# Info.plist is a fiction. FFmpeg is the largest such binary.
if [ "$FF_OS" = "darwin" ]; then
    export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.0}"
    # Packaging relocates each library into the bundle by rewriting its install
    # name into a longer path. That only fits when the linker reserved space for
    # it, and FFmpeg's own dylibs have several dependencies each.
    FF_CFLAGS="-arch $FF_CLANG_ARCH -mmacosx-version-min=$MACOSX_DEPLOYMENT_TARGET"
    FF_LDFLAGS="-arch $FF_CLANG_ARCH -mmacosx-version-min=$MACOSX_DEPLOYMENT_TARGET"
    FF_LDFLAGS="$FF_LDFLAGS -Wl,-headerpad_max_install_names"
    FF_EXTRA+=(--extra-cflags="$FF_CFLAGS")
    FF_EXTRA+=(--extra-ldflags="$FF_LDFLAGS")
fi

mkdir -p "$WORK/src" "$WORK/install/$TARGET" "$PREFIX"

# x86 assembly reaches FFmpeg and x264 through nasm, and both fall back to C
# kernels without it -- a build that silently loses every SIMD path is worse than
# a build that stops and says what to install, because the difference only shows
# up as a much slower encoder after release.
if [ "$FF_OS" = "darwin" ] || [ "$TARGET" = "x86_64-unknown-linux-gnu" ]; then
    if ! command -v nasm >/dev/null 2>&1; then
        echo "nasm is required to build FFmpeg for $TARGET (install nasm)" >&2
        exit 1
    fi
fi

fetch_at() {
    local repo="$1" commit="$2" destination="$3"
    if [ -d "$destination/.git" ] && [ "$(git -C "$destination" rev-parse HEAD 2>/dev/null)" = "$commit" ]; then
        return 0
    fi
    rm -rf "$destination"
    log "Fetching $repo@$commit"
    git init -q "$destination"
    git -C "$destination" remote add origin "$repo"
    # A shallow fetch of one commit: the history is not needed to build a tag.
    # Losing the network mid-fetch is common enough on a slow route that one
    # attempt is not a verdict.
    local attempt=1 status=1
    while [ "$attempt" -le 4 ]; do
        if git -C "$destination" fetch --depth 1 origin "$commit"; then
            status=0
            break
        fi
        log "Fetch attempt $attempt failed; retrying"
        attempt=$((attempt + 1))
        sleep $((attempt * 2))
    done
    if [ "$status" -ne 0 ]; then
        echo "could not fetch $repo@$commit after 4 attempts" >&2
        echo "If this host needs a proxy, export https_proxy/HTTPS_PROXY first." >&2
        exit 1
    fi
    git -C "$destination" checkout -q FETCH_HEAD
    local actual
    actual="$(git -C "$destination" rev-parse HEAD)"
    if [ "$actual" != "$commit" ]; then
        echo "expected $commit but checked out $actual" >&2
        exit 1
    fi
}

# -- x264: the only external encoder the release needs ---------------------
if [ ! -f "$X264_PREFIX/lib/libx264.a" ] && [ ! -f "$X264_PREFIX/lib/libx264.dylib" ]; then
    fetch_at "$X264_REPO" "$X264_COMMIT" "$SRC/x264"
    log "Building x264 for $TARGET"
    pushd "$SRC/x264" >/dev/null
    case "$FF_OS" in
        darwin)
            X264_FLAGS=(--enable-static --enable-pic)
            if [ "$TARGET" = "x86_64-apple-darwin" ]; then
                X264_FLAGS+=(--host=x86_64-apple-darwin)
            else
                X264_FLAGS+=(--host=aarch64-apple-darwin)
            fi
            # x264's configure drives nasm for the assembly kernels. clang spells
            # the arm64 architecture `arm64`, not the triple's `aarch64`.
            if [ "$TARGET" = "x86_64-apple-darwin" ]; then
                X264_ARCH="x86_64"
            else
                X264_ARCH="arm64"
            fi
            X264_FLAGS+=(--extra-cflags="-arch $X264_ARCH -mmacosx-version-min=$MACOSX_DEPLOYMENT_TARGET")
            ;;
        *)
            # x264's configure takes the architecture from `--host`; leaving it
            # at x86_64 would build the x86 assembly kernels for an arm64 target.
            X264_FLAGS=(--enable-static --enable-pic "--host=$TARGET")
            ;;
    esac
    # Logged rather than discarded: silencing these hid a configure failure that
    # took a CI run to notice, and the tail is what says why.
    if ! ./configure --prefix="$X264_PREFIX" "${X264_FLAGS[@]}" >"$WORK/configure-x264-$TARGET.log" 2>&1; then
        echo "x264 configure failed; see $WORK/configure-x264-$TARGET.log" >&2
        tail -20 "$WORK/configure-x264-$TARGET.log" >&2
        exit 1
    fi
    if ! make -j"$JOBS" >"$WORK/make-x264-$TARGET.log" 2>&1; then
        echo "x264 build failed; see $WORK/make-x264-$TARGET.log" >&2
        tail -20 "$WORK/make-x264-$TARGET.log" >&2
        exit 1
    fi
    make install >"$WORK/install-x264-$TARGET.log" 2>&1
    popd >/dev/null
else
    log "Reusing x264 in $X264_PREFIX"
fi

# -- FFmpeg ----------------------------------------------------------------
fetch_at "$FFMPEG_REPO" "$FFMPEG_COMMIT" "$SRC/ffmpeg"
# FFmpeg finds `libx264` through pkg-config, not through the include and library
# flags alone, so the prefix this script just populated has to be discoverable.
# Without it `configure` stops at "ERROR: x264 not found using pkg-config".
export PKG_CONFIG_PATH="$X264_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
log "Configuring FFmpeg for $TARGET"
pushd "$SRC/ffmpeg" >/dev/null

# Keep the encoders the editor offers with this recipe. The macOS hardware
# encoders are enabled in FF_EXTRA. Import still uses the full decoder set.
CONFIGURE=(
    --prefix="$PREFIX"
    --disable-programs --disable-doc --disable-debug
    --disable-static --enable-shared
    --enable-pic --enable-runtime-cpudetect --disable-autodetect
    --enable-gpl --enable-version3
    --enable-libx264
    --disable-encoders --enable-encoder=libx264,aac,flac,pcm_s16le
    --extra-cflags="-I$X264_PREFIX/include"
    --extra-ldflags="-L$X264_PREFIX/lib"
    "${FF_ARCH_FLAGS[@]}"
    "${FF_EXTRA[@]}"
)
: > "$CACHE_STAMP"
./configure "${CONFIGURE[@]}" >"$WORK/configure-$TARGET.log" 2>&1 || {
    echo "configure failed; see $WORK/configure-$TARGET.log" >&2
    tail -30 "$WORK/configure-$TARGET.log" >&2
    exit 1
}
log "Building FFmpeg for $TARGET (this takes a while)"
make -j"$JOBS" >"$WORK/make-$TARGET.log" 2>&1 || {
    echo "make failed; see $WORK/make-$TARGET.log" >&2
    tail -30 "$WORK/make-$TARGET.log" >&2
    exit 1
}
make install >"$WORK/install-$TARGET.log" 2>&1
popd >/dev/null
printf '%s\n' "$BUILD_SIGNATURE" > "$CACHE_STAMP"

log "FFmpeg for $TARGET installed in $PREFIX"
# The application's build script reads this.
echo "FFMPEG_DIR=$PREFIX"
