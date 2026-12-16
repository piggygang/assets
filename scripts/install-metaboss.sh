#!/usr/bin/env bash
# Installs the two Metaboss releases the metadata update uses (PIG-204) as .tools/metaboss-<version>.
# The runbook calls those paths, never a metaboss on PATH, so every run uses these exact builds.
#
#   bash scripts/install-metaboss.sh
#
# 0.49.0 sends Token Metadata's UpdateV1: Piggy SOL Gang and Pig Mud, whose mints are NonFungible.
# 0.17.0 sends the older UpdateMetadataAccountV2: every mint with no token standard, which is all
# of Piggy Girl Gang. UpdateV1 can't update those (docs/metadata-update-runbook.md says why).
#
# Each binary is the release's own download, checked against the sha256 below. GitHub publishes
# the 0.49.0 digests; 0.17.0 predates that, so its digests were taken from the downloads on
# 2026-12-14. The macOS arm64 one matches the copy installed on 2026-08-29, minutes before
# Piggy Girl Gang's URIs were last changed on mainnet.
set -euo pipefail

cd "$(dirname "$0")/.."

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) asset=metaboss-macos-m1-latest ;;
  Darwin-x86_64) asset=metaboss-macos-intel-latest ;;
  Linux-x86_64) asset=metaboss-ubuntu-latest ;;
  *) echo "no Metaboss release for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac

sha256_of() {
  case "$1 $2" in
    "0.49.0 metaboss-macos-m1-latest") echo 7df2d1b7cd56130b2d78809988bba210134185e1a9004b8897125e78da3c329f ;;
    "0.49.0 metaboss-macos-intel-latest") echo 4158ac380780272aee378169a45a8cc3aa0ad92518ff75e3525acf34149569d9 ;;
    "0.49.0 metaboss-ubuntu-latest") echo 2ce79ebe736d7719b1d992d1ae7f27764d6e4a3378c7b87499eca30cda52693e ;;
    "0.17.0 metaboss-macos-m1-latest") echo 716cbbc9f1cf42d5a4e9cdd9428bb7eacc98c2e52286d0c392ca9bcfcdfe4bb1 ;;
    "0.17.0 metaboss-macos-intel-latest") echo 5913cdf5c8262bd13949a787e8fe4e11749b495815e86eec39cfc2512a10e13a ;;
    "0.17.0 metaboss-ubuntu-latest") echo 85d292b86c852820c1c7b869bc81dc351877317f63e0bf50020898130e314f5b ;;
  esac
}

mkdir -p .tools
for version in 0.49.0 0.17.0; do
  bin=".tools/metaboss-$version"
  want="$(sha256_of "$version" "$asset")"
  if [[ -x "$bin" ]] && [[ "$(shasum -a 256 "$bin" | cut -d' ' -f1)" == "$want" ]]; then
    echo "$bin is installed"
    continue
  fi
  curl -sSfL -o "$bin.tmp" "https://github.com/samuelvanderwaal/metaboss/releases/download/v$version/$asset"
  got="$(shasum -a 256 "$bin.tmp" | cut -d' ' -f1)"
  if [[ "$got" != "$want" ]]; then
    rm -f "$bin.tmp"
    echo "$asset v$version: sha256 $got, expected $want" >&2
    exit 1
  fi
  chmod +x "$bin.tmp"
  mv "$bin.tmp" "$bin"
  echo "$bin: $("$bin" --version)"
done
