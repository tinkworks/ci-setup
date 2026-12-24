#!/usr/bin/env bash
# Gets the pinned ci-setup binary on a machine that has no ci-setup. Copy this file into a repository that needs
# it; it needs nothing else from here, only bash, curl, tar, awk and sha256sum or shasum.
#
#   scripts/get-ci-setup.sh                      prints the checked binary's path
#   scripts/get-ci-setup.sh tools path <tool>    runs it with these arguments, in the current directory
#
# Like `ci-setup tools`, it reads `ci-setup <version>` from ci/tools.txt and `<sha256>  <archive>` from
# ci/tools.sha256 in the current directory, and keeps the binary in $PINNED_DIR, else target/tools, as
# ci-setup-<sha256>. A download's SHA-256 is checked before it is unpacked or run, and no option
# skips that. A binary already there under that name isn't checked again.
#
# Its own exit codes are those of `ci-setup tools path`: 1 a pin is missing or malformed, or the disk refused a
# write; 5 the download failed after its retries (rerun); 11 the SHA-256 is not the pinned one, or the archive could
# not be unpacked. 2: no build for this machine. With arguments, any other code is ci-setup's.
set -euo pipefail

die() { echo "get-ci-setup: $2" >&2; exit "$1"; }

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") target=x86_64-unknown-linux-musl ;;
  "Linux aarch64") target=aarch64-unknown-linux-musl ;;
  "Darwin arm64") target=aarch64-apple-darwin ;;
  *) die 2 "no prebuilt binary for $(uname -sm)" ;;
esac

# Every match is printed, so a pin that is there twice is malformed below, not a guess.
version=$(awk '$1 == "ci-setup" { print $2 }' ci/tools.txt) || die 1 "could not read ci/tools.txt"
[[ "$version" =~ ^[0-9A-Za-z.+-]+$ ]] || die 1 "ci/tools.txt needs one line 'ci-setup <version>', found '$version'"
archive="ci-setup-$target-v$version.tar.gz"
want=$(awk -v n="$archive" '$2 == n { print $1 }' ci/tools.sha256) || die 1 "could not read ci/tools.sha256"
[[ "$want" =~ ^[0-9a-f]{64}$ ]] || die 1 "ci/tools.sha256 needs one SHA-256 for $archive, found '$want'"

sum() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi; }

dir=${PINNED_DIR:-target/tools}
[[ "$dir" == /* ]] || dir="$PWD/$dir"
bin="$dir/ci-setup-$want"
if [[ ! -f "$bin" || ! -x "$bin" ]]; then
  [[ ! -d "$bin" ]] || die 1 "$bin is a directory"
  mkdir -p "$dir" || die 1 "could not make $dir"
  tmp=$(mktemp -d "$dir/.get-ci-setup.XXXXXX") || die 1 "could not write in $dir"
  trap 'rm -rf "$tmp"' EXIT
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --retry-max-time 60 --connect-timeout 10 --max-time 60 -o "$tmp/$archive" \
    "https://github.com/tinkworks/ci-setup/releases/download/v$version/$archive" >&2 || die 5 "could not download $archive"
  got=$(sum <"$tmp/$archive") || die 11 "could not compute the SHA-256 of $archive"
  got=${got%% *}
  [[ "$got" == "$want" ]] || die 11 "$archive has SHA-256 '$got', not the pinned $want"
  tar -xzf "$tmp/$archive" -C "$tmp" ci-setup || die 11 "could not unpack $archive"
  [[ -f "$tmp/ci-setup" && ! -L "$tmp/ci-setup" && -x "$tmp/ci-setup" ]] || die 11 "$archive has no program ci-setup"
  mv -f "$tmp/ci-setup" "$bin" || die 1 "could not write $bin"
  # `exec` below runs no trap.
  rm -rf "$tmp"
  trap - EXIT
fi
if [[ $# -eq 0 ]]; then echo "$bin"; else exec "$bin" "$@"; fi
