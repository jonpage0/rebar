#!/bin/sh
# Universal POSIX launcher for the agy-devkit Antigravity plugin.
# Stdout is reserved strictly for MCP JSON-RPC frames; all logs go to stderr.
set -eu

log() {
  printf 'agy-devkit: %s\n' "$*" >&2
}

die() {
  printf 'agy-devkit: error: %s\n' "$*" >&2
  exit 1
}

# Resolve PLUGIN_ROOT relative to this script when not provided by Antigravity.
if [ -z "${PLUGIN_ROOT:-}" ]; then
  script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
  PLUGIN_ROOT=$(CDPATH= cd -- "$script_dir/.." && pwd)
fi

# 1. Offline bundled binary takes precedence (zero network or PLUGIN_DATA required).
bundled_bin="${PLUGIN_ROOT}/bin/agy-devkit"
if [ -f "$bundled_bin" ] && [ -x "$bundled_bin" ]; then
  if [ "$#" -gt 0 ]; then
    exec "$bundled_bin" "$@"
  else
    exec "$bundled_bin"
  fi
fi

# 2. Resolve plugin version from AGY_DEVKIT_VERSION or plugin.json.
version="${AGY_DEVKIT_VERSION:-}"
if [ -z "$version" ] && [ -f "${PLUGIN_ROOT}/plugin.json" ]; then
  version=$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${PLUGIN_ROOT}/plugin.json" | head -n 1)
fi
case "$version" in
  ""|*[!A-Za-z0-9._+-]*)
    die "could not determine a valid plugin version from ${PLUGIN_ROOT}/plugin.json"
    ;;
esac

# 3. Detect host OS and architecture.
if [ -n "${AGY_DEVKIT_TARGET:-}" ]; then
  target="$AGY_DEVKIT_TARGET"
else
  uname_s=$(uname -s)
  uname_m=$(uname -m)
  case "$uname_s" in
    Darwin) os="darwin" ;;
    Linux)  os="linux" ;;
    *)      die "unsupported operating system: ${uname_s} (supported: darwin-arm64, darwin-x64, linux-x64, linux-arm64)" ;;
  esac
  case "$uname_m" in
    arm64|aarch64) arch="arm64" ;;
    x86_64|amd64)  arch="x64" ;;
    *)             die "unsupported architecture: ${uname_m} (supported: darwin-arm64, darwin-x64, linux-x64, linux-arm64)" ;;
  esac
  target="${os}-${arch}"
fi

case "$target" in
  darwin-arm64|darwin-x64|linux-x64|linux-arm64) ;;
  *) die "unsupported target platform: ${target}" ;;
esac

# 4. Check writable cache in PLUGIN_DATA.
data_dir="${PLUGIN_DATA:-}"
if [ -z "$data_dir" ]; then
  if [ -n "${XDG_CACHE_HOME:-}" ]; then
    data_dir="${XDG_CACHE_HOME}/agy-devkit"
  elif [ -n "${HOME:-}" ]; then
    data_dir="${HOME}/.cache/agy-devkit"
  else
    die "PLUGIN_DATA is not set and no fallback cache directory is available"
  fi
fi

cache_dir="${data_dir}/bin"
cached_bin="${cache_dir}/agy-devkit-${version}"

if [ -f "$cached_bin" ] && [ -x "$cached_bin" ]; then
  if [ "$#" -gt 0 ]; then
    exec "$cached_bin" "$@"
  else
    exec "$cached_bin"
  fi
fi

# 5. Locate pinned SHA-256 checksum before attempting download.
asset_name="agy-devkit-${version}-${target}"
checksums_file="${PLUGIN_ROOT}/checksums.sha256"
if [ ! -f "$checksums_file" ]; then
  die "missing ${checksums_file}; install a release universal ZIP, an offline platform ZIP, or place the binary at ${bundled_bin}"
fi

expected_sha=$(awk -v target="$asset_name" '
  {
    sub(/\r$/, "")
    if ($0 ~ /^[[:space:]]*$/ || $0 ~ /^[[:space:]]*#/) next
    sha = $1
    file = $2
    sub(/^\*/, "", file)
    sub(/^\.\//, "", file)
    if (file == target) {
      print tolower(sha)
      exit
    }
  }
' "$checksums_file")

case "$expected_sha" in
  ""|*[!0-9a-f]*)
    die "missing or invalid SHA-256 entry for ${asset_name} in ${checksums_file}"
    ;;
esac
if [ "${#expected_sha}" -ne 64 ]; then
  die "invalid SHA-256 length for ${asset_name} in ${checksums_file}"
fi

# 6. Download binary into a temporary file on the same filesystem as the cache.
repo="${AGY_DEVKIT_REPO:-jonpage/agy-devkit}"
if [ -n "${AGY_DEVKIT_RELEASE_BASE_URL:-}" ]; then
  base_url="${AGY_DEVKIT_RELEASE_BASE_URL%/}"
else
  base_url="https://github.com/${repo}/releases/download/v${version}"
fi
download_url="${base_url}/${asset_name}"

mkdir -p -- "$cache_dir"
tmp_file="${cache_dir}/.agy-devkit-${version}.$$.tmp"
trap 'if [ -n "${tmp_file:-}" ]; then rm -f -- "$tmp_file"; fi' EXIT HUP INT TERM

log "downloading ${asset_name} from ${download_url}"
case "$download_url" in
  file://localhost/*)
    src_path="/${download_url#file://localhost/}"
    [ -f "$src_path" ] || die "release asset not found at ${src_path}"
    cp -- "$src_path" "$tmp_file"
    ;;
  file://*)
    src_path="${download_url#file://}"
    [ -f "$src_path" ] || die "release asset not found at ${src_path}"
    cp -- "$src_path" "$tmp_file"
    ;;
  *)
    if command -v curl >/dev/null 2>&1; then
      curl -fsSL --retry 3 --output "$tmp_file" "$download_url" >&2
    elif command -v wget >/dev/null 2>&1; then
      wget -qO "$tmp_file" "$download_url" >&2
    else
      die "neither curl nor wget is available to download ${download_url}"
    fi
    ;;
esac

# 7. Verify SHA-256 checksum using sha256sum or shasum.
if command -v sha256sum >/dev/null 2>&1; then
  actual_sha=$(sha256sum "$tmp_file" | awk '{print tolower($1)}')
elif command -v shasum >/dev/null 2>&1; then
  actual_sha=$(shasum -a 256 "$tmp_file" | awk '{print tolower($1)}')
else
  die "neither sha256sum nor shasum is available to verify ${asset_name}"
fi

if [ "$actual_sha" != "$expected_sha" ]; then
  die "SHA-256 verification failed for ${asset_name}: expected ${expected_sha}, got ${actual_sha}"
fi

# 8. Publish atomically into PLUGIN_DATA/bin and exec.
chmod 0755 "$tmp_file"
mv -f -- "$tmp_file" "$cached_bin"
tmp_file=""
trap - EXIT HUP INT TERM

log "verified and cached ${cached_bin}"
if [ "$#" -gt 0 ]; then
  exec "$cached_bin" "$@"
else
  exec "$cached_bin"
fi
