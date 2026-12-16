#!/usr/bin/env bash
# Build vintrdp.exe for Windows NT 4.0, or Windows XP, with ruststdwinnt4's toolchain.
#
#   scripts/dist/build-nt4.sh --arch arm|x86|xp-arm64|xp-arm|xp-x86|xp-x64 [--tls] [options]
#
# xp-* are Windows XP (ruststdwinnt4's *-xp-windows-msvc: ARM64 and 32-bit ARM are PiXP's,
# x86 and x64 Microsoft's); the .exe is then vintrdp-xp-<arch>.exe, checked against XP's
# exports. --tls takes VINTRDP_DEPS from build-deps-nt4.sh --arch xp-*.
#
# arm is NT 4.0 on ARM (PINT, on the Raspberry Pi), x86 is NT 4.0 on x86 (and the
# build to try on Alpha under FX!32). Without --tls the front-end is pure Rust: RDP's
# own encryption, sound through waveOut. --tls adds TLS and NLA (and VeNCrypt for VNC)
# through GnuTLS: VINTRDP_DEPS names its libraries for NT 4.0, from build-deps-nt4.sh,
# which bring the C99 layer they were built with; no compiler is needed here. ruststdwinnt4's
# cargo-nt4 builds std for NT 4.0 and checks that every import is one NT 4.0 SP0
# exports; this script checks the finished .exe again. Leaves it in --out as
# vintrdp-nt4-<arch>.exe.
#
# ruststdwinnt4 is found through RUSTSTDWINNT4=path, else ../ruststdwinnt4 next to
# this repository. Needs: rustup (cargo-nt4 uses the Rust its rust-toolchain.toml
# pins, with rust-src), Python 3, and LLVM's llvm-windres with clang (which it
# preprocesses with) for the icon and manifest.
# Runs on Linux and macOS; nothing proprietary is needed.
source "$(dirname "$0")/lib.sh"

parse_common_args "$@"
set -- ${REST[@]+"${REST[@]}"}
ARCH="" TLS=0
while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="${2:-}"; shift 2 ;;
        --tls) TLS=1; shift ;;
        -h|--help) sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; common_usage; exit 0 ;;
        *) die "unknown option: $1" ;;
    esac
done
# SYSTEM and VERSION: what the finished .exe is checked against (tools/peinfo.py).
SYSTEM="NT 4.0 SP0" VERSION=4.0 NAME=vintrdp-nt4-$ARCH
case "$ARCH" in
    arm) NT4_TARGET=thumbv7a-nt4-windows-msvc ;;
    x86) NT4_TARGET=i686-nt4-windows-msvc ;;
    xp-arm64) NT4_TARGET=aarch64-xp-windows-msvc ;;
    xp-arm) NT4_TARGET=thumbv7a-xp-windows-msvc ;;
    xp-x86) NT4_TARGET=i686-xp-windows-msvc ;;
    xp-x64) NT4_TARGET=x86_64-xp-windows-msvc ;;
    *) die "--arch arm, x86, xp-arm64, xp-arm, xp-x86 or xp-x64 is required" ;;
esac
case "$ARCH" in
    xp-x64) SYSTEM="Windows XP x64" VERSION=5.2 NAME=vintrdp-xp-x64 ;;
    xp-*) SYSTEM="Windows XP SP1" VERSION=5.1 NAME=vintrdp-$ARCH ;;
esac
export NT4_TARGET
FEATURES=sound
if [ "$TLS" = 1 ]; then
    [ -n "${VINTRDP_DEPS:-}" ] && [ -f "$VINTRDP_DEPS/lib/libgnutls.lib" ] \
        || die "--tls needs VINTRDP_DEPS: GnuTLS for NT 4.0 from scripts/dist/build-deps-nt4.sh"
    VINTRDP_DEPS=$(cd "$VINTRDP_DEPS" && pwd)
    # Link the C libraries with the C99 layer they were built with, against NT 4.0's
    # msvcrt.dll, through ruststdwinnt4's own import libraries.
    export VINTRDP_DEPS NT4_C99_LIB="$VINTRDP_DEPS/lib/nt4c99.lib"
    FEATURES=sound,tls
fi

NT4="${RUSTSTDWINNT4:-$DIST_ROOT/../ruststdwinnt4}"
[ -x "$NT4/tools/cargo-nt4" ] || die "ruststdwinnt4 not found at $NT4 (set RUSTSTDWINNT4)"
NT4=$(cd "$NT4" && pwd)
need python3

# The pinned Rust, with the std source cargo-nt4 patches.
if command -v rustup >/dev/null 2>&1; then
    CHANNEL=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$NT4/rust-toolchain.toml")
    rustup toolchain list | grep -q "^$CHANNEL-" && rustup component list --toolchain "$CHANNEL" --installed | grep -q '^rust-src' \
        || rustup toolchain install "$CHANNEL" --profile minimal --component rust-src
fi

# build.rs compiles the icon and manifest with llvm-windres, which it finds on PATH
# (it also tries llvm-windres-NN); put a versioned LLVM's bin directory there when
# only that has the plain name.
if [ -z "${WINDRES:-}" ] && ! command -v llvm-windres >/dev/null 2>&1; then
    for d in /usr/lib/llvm-*/bin /opt/homebrew/opt/llvm/bin /usr/local/opt/llvm/bin; do
        [ -x "$d/llvm-windres" ] && { PATH="$PATH:$d"; break; }
    done
fi

EXE="$OUT_DIR/$NAME.exe"
BUILT="$(release_dir "$NT4_TARGET")/vintrdp.exe"
if [ "$SKIP_BUILD" != 1 ]; then
    # cargo-nt4 points the windows crates at its NT 4.0 copies, which cargo records in
    # Cargo.lock; the repository's lock file is put back afterwards.
    LOCK=$(mktemp)
    cp Cargo.lock "$LOCK"
    trap 'cp "$LOCK" Cargo.lock; rm -f "$LOCK"' EXIT
    group_start "cargo-nt4 build vintrdp ($NT4_TARGET)"
    "$NT4/tools/cargo-nt4" build --release -p vintrdp --no-default-features --features "$FEATURES"
    group_end
fi
[ -f "$BUILT" ] || die "no $BUILT"

cp "$BUILT" "$EXE"
group_start "$SYSTEM import check"
python3 "$NT4/tools/peinfo.py" "$EXE" --defs "$NT4/imports/$ARCH" --system "$SYSTEM" --max-version "$VERSION" \
    | grep -v '^\(sections\|relocations\) ' \
    || die "$NAME.exe needs what $SYSTEM lacks"
group_end
log "done: $EXE"
