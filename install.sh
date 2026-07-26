#!/usr/bin/env bash
set -Eeuo pipefail

repo="${CODEX_THREAD_TITLE_REPOSITORY:-LeeKai233/codex-thread-title}"
version="${CODEX_THREAD_TITLE_VERSION:-latest}"
install_dir="${CODEX_THREAD_TITLE_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s):$(uname -m)" in
  Linux:x86_64|Linux:amd64) target="x86_64-unknown-linux-gnu" ;;
  *) printf 'codex-thread-title: this release currently supports Linux/WSL x64 only\n' >&2; exit 1 ;;
esac

if [[ "$version" == "latest" ]]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/v$version"
fi

asset="codex-thread-title-$target"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl --fail --location --silent --show-error "$base/$asset" -o "$tmp/$asset"
curl --fail --location --silent --show-error "$base/$asset.sha256" -o "$tmp/$asset.sha256"

expected="$(awk '{print $1}' "$tmp/$asset.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
else
  actual="$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')"
fi
[[ "$expected" == "$actual" ]] || { printf 'codex-thread-title: SHA256 verification failed\n' >&2; exit 1; }

mkdir -p "$install_dir"
install -m 0755 "$tmp/$asset" "$install_dir/codex-thread-title"
"$install_dir/codex-thread-title" scheduler --restart >/dev/null 2>&1 || true
"$install_dir/codex-thread-title" config ensure-title >/dev/null 2>&1 || true
printf 'Installed codex-thread-title to %s/codex-thread-title\n' "$install_dir"
if [[ ":${PATH}:" != *":$install_dir:"* ]]; then
  printf 'Add %s to PATH before enabling Codex hooks.\n' "$install_dir"
fi
