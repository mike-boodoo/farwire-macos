#!/usr/bin/env bash
# Installs the latest farwire release (farwire.vst3 and farwire.clap) so your DAW can load them.
#
#   ./install-macos.sh              install the latest release for your user
#   ./install-macos.sh --system     install for every user on this Mac (asks for your password)
#   ./install-macos.sh --build      build from this source checkout instead (a -dev version, never updated)
#   ./install-macos.sh --uninstall  remove farwire from both the user and system plug-in folders
#
# From a source checkout it downloads the latest release from GitHub and checks its SHA-256.
# A release has a version number and updates itself from the plugin window.
# With --build, the first run installs what is missing:
#   - Apple's Command Line Tools (a macOS prompt; a few minutes)
#   - Rust (through rustup, into your user folder), with the Intel and Apple Silicon targets
# then builds a universal plug-in (Intel + Apple Silicon) and copies it to:
#   ~/Library/Audio/Plug-Ins/VST3/farwire.vst3
#   ~/Library/Audio/Plug-Ins/CLAP/farwire.clap
# (/Library/Audio/Plug-Ins/... with --system). It also puts farwire-relay, farwire-session
# and farwire-feature-server in the "dist" folder.
#
# From a downloaded build (farwire.vst3 and farwire.clap next to this script), it skips the
# build and installs those.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
USER_VST3="$HOME/Library/Audio/Plug-Ins/VST3"
USER_CLAP="$HOME/Library/Audio/Plug-Ins/CLAP"
SYSTEM_VST3="/Library/Audio/Plug-Ins/VST3"
SYSTEM_CLAP="/Library/Audio/Plug-Ins/CLAP"
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
BINS=(relay session feature-server)

# The release the plugin itself updates from.
LATEST_URL="https://github.com/mike-boodoo/farwire-macos/releases/latest/download/latest.txt"
PLATFORM=macos-universal

SYSTEM=0
UNINSTALL=0
BUILD=0
VERSION=""
for arg in "$@"; do
  case "$arg" in
    --system) SYSTEM=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --build) BUILD=1 ;;
    -h|--help) sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "Unknown option: $arg (try --help)" >&2; exit 2 ;;
  esac
done

if [ -t 1 ]; then C=$'\033[36m'; G=$'\033[32m'; Y=$'\033[33m'; R=$'\033[0m'; else C=; G=; Y=; R=; fi
step() { printf '\n%s==> %s%s\n' "$C" "$1" "$R"; }
done_() { printf '    %s%s%s\n' "$G" "$1" "$R"; }
warn() { printf '    %s%s%s\n' "$Y" "$1" "$R"; }
die() { printf '\nfarwire: %s\n' "$1" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || die "this installer is for macOS."

# Runs a command with sudo only when the target folder isn't writable by us.
as_needed() {
  local dir="$1"; shift
  case "$dir" in "$HOME"/*) "$@"; return ;; esac
  if [ -w "$dir" ] || { [ ! -e "$dir" ] && [ -w "$(dirname "$dir")" ]; }; then "$@"; else sudo "$@"; fi
}

# ---------------------------------------------------------------- uninstall
if [ "$UNINSTALL" = 1 ]; then
  step "Removing farwire"
  for p in "$USER_VST3/farwire.vst3" "$USER_CLAP/farwire.clap" \
           "$SYSTEM_VST3/farwire.vst3" "$SYSTEM_CLAP/farwire.clap"; do
    if [ -e "$p" ]; then as_needed "$(dirname "$p")" rm -rf "$p" && done_ "removed $p"; fi
  done
  echo
  echo "farwire is uninstalled. Your identity key stays in ~/Library/Application Support/farwire."
  exit 0
fi

echo "farwire installer for macOS"
echo "Source: $ROOT"

# ---------------------------------------------------------------- build (source checkout only)
if [ -d "$ROOT/farwire.vst3" ] && [ -e "$ROOT/farwire.clap" ]; then
  BUILT="$ROOT"
  step "Using the plug-ins that came with this download"
  done_ "$BUILT"
elif [ "$BUILD" = 0 ]; then
  step "Downloading the latest farwire release"
  latest="$(curl -fsSL "$LATEST_URL")" \
    || die "couldn't reach $LATEST_URL. Check your internet connection, or build from source with: ./install-macos.sh --build"
  VERSION="$(printf '%s\n' "$latest" | sed -n 's/^version[[:space:]]*//p' | head -n 1)"
  asset="$(printf '%s\n' "$latest" | grep "^$PLATFORM " | head -n 1 || true)"
  [ -n "$VERSION" ] && [ -n "$asset" ] || die "the latest release has no $PLATFORM build. Build from source with: ./install-macos.sh --build"
  read -r _ sha url <<<"$asset"
  done_ "v$VERSION"
  WORK="$(mktemp -d "${TMPDIR:-/tmp}/farwire-install.XXXXXX")"
  trap 'rm -rf "$WORK"' EXIT
  curl -fsSL -o "$WORK/farwire.zip" "$url" || die "couldn't download $url"
  got="$(shasum -a 256 "$WORK/farwire.zip" | cut -d' ' -f1)"
  [ "$got" = "$sha" ] || die "the download doesn't match its checksum (got $got, expected $sha). Try again."
  done_ "checksum matches"
  BUILT="$WORK/release"
  ditto -x -k "$WORK/farwire.zip" "$BUILT"
  [ -d "$BUILT/farwire.vst3" ] && [ -e "$BUILT/farwire.clap" ] || die "the v$VERSION download doesn't contain farwire.vst3 and farwire.clap."
  DIST="$ROOT/dist"
  mkdir -p "$DIST"
  for f in "$BUILT"/farwire-*; do [ -f "$f" ] && cp -f "$f" "$DIST/"; done
  done_ "unpacked"
else
  BUILT="$ROOT/target/bundled"
  [ -f "$ROOT/Cargo.toml" ] || die "no farwire.vst3 here and no source to build it from."

  step "Checking for Apple's Command Line Tools"
  if xcode-select -p >/dev/null 2>&1; then
    done_ "found ($(xcode-select -p))"
  else
    warn "Not found. macOS will ask to install them; choose Install and wait for it to finish."
    xcode-select --install >/dev/null 2>&1 || true
    until xcode-select -p >/dev/null 2>&1; do sleep 10; done
    done_ "installed"
  fi

  step "Checking for Rust"
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  if command -v cargo >/dev/null 2>&1; then
    done_ "$(cargo --version)"
  else
    echo "    Not found. Installing Rust with rustup (into your user folder)..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
    done_ "$(cargo --version)"
  fi
  rustup target add "${TARGETS[@]}" >/dev/null
  done_ "targets: ${TARGETS[*]}"

  step "Building farwire for Intel and Apple Silicon (the first build takes several minutes)"
  cd "$ROOT"
  cargo xtask bundle-universal farwire-plugin --release || die "building the plug-in failed. See the messages above."
  DIST="$ROOT/dist"
  mkdir -p "$DIST"
  for t in "${TARGETS[@]}"; do
    args=(); for b in "${BINS[@]}"; do args+=(--bin "$b"); done
    cargo build --release -p farwire "${args[@]}" --target "$t" || die "building the relay failed. See the messages above."
  done
  for b in "${BINS[@]}"; do
    lipo -create -output "$DIST/farwire-$b" \
      "$ROOT/target/aarch64-apple-darwin/release/$b" "$ROOT/target/x86_64-apple-darwin/release/$b"
  done
  [ -d "$BUILT/farwire.vst3" ] && [ -e "$BUILT/farwire.clap" ] \
    || die "the build finished but $BUILT doesn't contain farwire.vst3 and farwire.clap."
  codesign --force --deep --sign - "$BUILT/farwire.vst3" "$BUILT/farwire.clap"
  done_ "built and signed (ad hoc): $BUILT"
fi

# ---------------------------------------------------------------- install
if [ "$SYSTEM" = 1 ]; then VST3="$SYSTEM_VST3"; CLAP="$SYSTEM_CLAP"; else VST3="$USER_VST3"; CLAP="$USER_CLAP"; fi
step "Installing the plug-in"
[ "$SYSTEM" = 1 ] && echo "    Copying to the system plug-in folders (macOS will ask for your password)..."
for pair in "farwire.vst3:$VST3" "farwire.clap:$CLAP"; do
  name="${pair%%:*}"; dir="${pair#*:}"
  as_needed "$dir" mkdir -p "$dir"
  as_needed "$dir" rm -rf "$dir/$name"
  as_needed "$dir" ditto "$BUILT/$name" "$dir/$name"
  # A downloaded build is quarantined; the DAW would refuse to load it.
  as_needed "$dir" xattr -dr com.apple.quarantine "$dir/$name" 2>/dev/null || true
  done_ "installed $dir/$name"
done

echo
if [ -n "$VERSION" ]; then printf '%sfarwire v%s is installed.%s\n' "$G" "$VERSION" "$R"; else printf '%sfarwire is installed.%s\n' "$G" "$R"; fi
[ "$BUILD" = 1 ] && printf '  %sThis is a development build (its version ends in -dev): it is never offered updates.%s\n' "$Y" "$R"
echo "  1. Open your DAW and rescan plug-ins (or restart it)."
echo "  2. Add \"farwire\" as an effect on a track (VST3, or CLAP where your DAW supports it)."
echo "  3. Open its window: start a session, or paste an invite link or code to join one."
[ -d "${DIST:-}" ] && echo "  The relay server and command-line tool are in $DIST"
exit 0
