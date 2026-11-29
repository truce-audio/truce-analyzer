#!/usr/bin/env bash
# Release driver for the macOS half of a truce-analyzer release.
#
# Tags HEAD as v<package-version> (read from Cargo.toml), builds the
# signed `.pkg` installer, and creates / updates the matching GitHub
# release. Run this first; then run `scripts/release-windows.sh` from
# WSL on a Windows machine to attach the matching `.exe`.
#
# Requires: gh, cargo, and an authenticated GitHub CLI session. The
# script installs / upgrades cargo-truce from crates.io to a version
# matching the `truce` requirement in Cargo.toml.
#
# Usage: scripts/release-macos.sh [--no-notarize]
#
# The installer is notarized through the `TRUCE_NOTARY` keychain profile
# (`xcrun notarytool store-credentials`). If that profile can't reach
# the notary service the release stops, showing Apple's error (an
# expired developer agreement answers 403): an unnotarized installer is
# rejected by Gatekeeper, so shipping one takes an explicit
# --no-notarize. Before anything is uploaded the built .pkg is checked:
# signed with a Developer ID Installer certificate and, unless
# --no-notarize, notarized with the ticket stapled.

set -euo pipefail

notarize=1
for arg in "$@"; do
    case "$arg" in
        --no-notarize) notarize=0 ;;
        *)
            echo "usage: scripts/release-macos.sh [--no-notarize]" >&2
            exit 2
            ;;
    esac
done

cd "$(git rev-parse --show-toplevel)"

# --- parse versions from Cargo.toml --------------------------------------

pkg_version=$(awk -F\" '/^version[[:space:]]*=/ { print $2; exit }' Cargo.toml)
truce_version=$(sed -n 's/^truce[[:space:]]\{1,\}=.*version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -1)

if [[ -z "$pkg_version" || -z "$truce_version" ]]; then
    echo "could not parse package version or truce version from Cargo.toml" >&2
    exit 1
fi

release_tag="v$pkg_version"
echo "==> release tag: $release_tag (truce $truce_version)"

# --- preflight -----------------------------------------------------------

#if [[ -n "$(git status --porcelain)" ]]; then
#    echo "working tree is dirty — commit or stash first" >&2
#    exit 1
#fi

branch=$(git rev-parse --abbrev-ref HEAD)
if [[ "$branch" != "main" ]]; then
    echo "not on main (currently $branch) — refuse to release from a side branch" >&2
    exit 1
fi

git fetch --tags origin
if ! git diff --quiet "HEAD" "origin/$branch"; then
    echo "local main diverges from origin/$branch — push or pull first" >&2
    exit 1
fi

if ! command -v gh >/dev/null; then
    echo "gh CLI not installed (https://cli.github.com)" >&2
    exit 1
fi
gh auth status >/dev/null

notary_profile="TRUCE_NOTARY"
if (( notarize )); then
    echo "==> checking the $notary_profile notary profile"
    if ! notary_out=$(xcrun notarytool history --keychain-profile "$notary_profile" 2>&1); then
        echo "the $notary_profile notary profile can't reach the notary service:" >&2
        echo "$notary_out" | head -3 >&2
        echo "fix it (e.g. accept the pending agreement at developer.apple.com/account)," >&2
        echo "or pass --no-notarize to release an installer Gatekeeper will reject" >&2
        exit 1
    fi
fi

# --- tag + push ----------------------------------------------------------

if git rev-parse "refs/tags/$release_tag" >/dev/null 2>&1; then
    echo "==> tag $release_tag already exists, skipping git tag"
else
    echo "==> tagging $release_tag"
    git tag -a "$release_tag" -m "$release_tag"
    git push origin "$release_tag"
fi

# --- install cargo-truce -------------------------------------------------

echo "==> installing cargo-truce@^$truce_version (crates.io)"
# `--force` so an already-installed `cargo-truce` (from a previous
# release run or local dev work) is replaced rather than silently
# kept at the old version. `cargo install` is a no-op when the
# binary already exists, regardless of the requested version.
# `^` prefix so a bare major.minor like `0.52` is accepted as a
# SemVer range; `cargo install --version` rejects unqualified
# two-component versions outright.
cargo install cargo-truce --version "^$truce_version" --locked --force

# --- build installer -----------------------------------------------------

mkdir -p target/dist
rm -f target/dist/*.pkg

# `--formats` lists the release targets explicitly. AU v3's container is
# the standalone app - `Truce Analyzer.app` with the extension inside -
# so it ships the standalone too (cargo truce drops a separate
# `standalone` when `au3` is present). AAX stays out until PACE / iLok
# signing is set up; LV2 isn't packaged for macOS.
formats="clap,vst3,au2,au3"
if (( notarize )); then
    echo "==> packaging with notarization (formats: $formats)"
    cargo truce package --formats "$formats"
else
    echo "==> packaging WITHOUT notarization (--no-notarize; formats: $formats)"
    cargo truce package --no-notarize --formats "$formats"
fi

pkg_path=$(ls -1 target/dist/*.pkg 2>/dev/null | head -1)
if [[ -z "${pkg_path:-}" ]]; then
    echo "no .pkg produced under target/dist/" >&2
    exit 1
fi
echo "==> built $pkg_path"

# --- check the installer before it's published ---------------------------

echo "==> checking the installer's signature"
signature=$(pkgutil --check-signature "$pkg_path" 2>&1 || true)
if ! grep -q 'signed by a developer certificate issued by Apple for distribution' <<< "$signature" \
    || ! grep -q 'Developer ID Installer:' <<< "$signature"; then
    echo "$pkg_path isn't signed with a Developer ID Installer certificate:" >&2
    echo "$signature" | head -6 >&2
    echo "set the installer signing identity in .cargo/config.toml and re-run" >&2
    exit 1
fi
grep -m1 'Developer ID Installer:' <<< "$signature" | sed 's/^ */    /'

if (( notarize )); then
    echo "==> checking notarization"
    if ! xcrun stapler validate "$pkg_path" >/dev/null 2>&1; then
        echo "$pkg_path has no notarization ticket stapled" >&2
        exit 1
    fi
    if ! gatekeeper=$(spctl --assess --type install -vv "$pkg_path" 2>&1); then
        echo "Gatekeeper rejects $pkg_path:" >&2
        echo "$gatekeeper" >&2
        exit 1
    fi
    grep -m1 '^source=' <<< "$gatekeeper" | sed 's/^/    /'
else
    echo "==> not notarized (--no-notarize): Gatekeeper will reject this installer"
fi

# --- create or update release --------------------------------------------

prev_tag=$(git describe --tags --abbrev=0 "${release_tag}^" 2>/dev/null || true)
notes_file=$(mktemp)
trap 'rm -f "$notes_file"' EXIT

{
    echo "# $release_tag"
    echo
    echo "## Changes"
    echo
    if [[ -n "$prev_tag" ]]; then
        git log "$prev_tag..$release_tag" --pretty=format:"- %s"
    else
        git log --pretty=format:"- %s"
    fi
    echo
    echo
    echo "## Installers"
    echo
    echo "- macOS: \`$(basename "$pkg_path")\`"
    echo "- Windows: attached separately via \`scripts/release-windows.sh\` (WSL)"
} > "$notes_file"

# Optional extras — attach screenshots if the per-OS bake has run.
extras=()
for f in screenshots/analyzer_spectrum_macos.png screenshots/analyzer_diff_macos.png; do
    [[ -f "$f" ]] && extras+=("$f")
done

if gh release view "$release_tag" >/dev/null 2>&1; then
    echo "==> release $release_tag already exists — uploading .pkg"
    gh release upload "$release_tag" "$pkg_path" "${extras[@]}" --clobber
else
    echo "==> creating release $release_tag"
    gh release create "$release_tag" "$pkg_path" "${extras[@]}" \
        --title "$release_tag" \
        --notes-file "$notes_file"
fi

echo
echo "==> macOS release done."
echo "    Next, on a Windows machine (inside WSL):"
echo "      git fetch --tags origin"
echo "      ./scripts/release-windows.sh"
echo "    And on a Linux machine:"
echo "      git fetch --tags origin"
echo "      ./scripts/release-linux.sh"
