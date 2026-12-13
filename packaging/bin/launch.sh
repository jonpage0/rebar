#!/bin/sh
# Universal POSIX launcher for the rebar Antigravity plugin.
# Stdout is reserved strictly for MCP JSON-RPC frames; all logs go to stderr.
set -eu

log() {
  printf 'rebar: %s\n' "$*" >&2
}

die() {
  printf 'rebar: error: %s\n' "$*" >&2
  exit 1
}

# Resolve PLUGIN_ROOT relative to this script when not provided by Antigravity.
if [ -z "${PLUGIN_ROOT:-}" ]; then
  script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
  PLUGIN_ROOT=$(CDPATH='' cd -- "$script_dir/.." && pwd)
fi

# 1. Offline bundled binary takes precedence (zero network or PLUGIN_DATA required).
bundled_bin="${PLUGIN_ROOT}/bin/rebar"
if [ -f "$bundled_bin" ] && [ -x "$bundled_bin" ]; then
  if [ "$#" -gt 0 ]; then
    exec "$bundled_bin" "$@"
  else
    exec "$bundled_bin"
  fi
fi

# 2. Resolve plugin version from REBAR_VERSION or plugin.json.
version="${REBAR_VERSION:-}"
if [ -z "$version" ] && [ -f "${PLUGIN_ROOT}/plugin.json" ]; then
  version=$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${PLUGIN_ROOT}/plugin.json" | head -n 1)
fi
case "$version" in
  ""|*[!A-Za-z0-9._+-]*)
    die "could not determine a valid plugin version from ${PLUGIN_ROOT}/plugin.json"
    ;;
esac

# 3. Detect host OS and architecture.
if [ -n "${REBAR_TARGET:-}" ]; then
  target="$REBAR_TARGET"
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
    data_dir="${XDG_CACHE_HOME}/rebar"
  elif [ -n "${HOME:-}" ]; then
    data_dir="${HOME}/.cache/rebar"
  else
    die "PLUGIN_DATA is not set and no fallback cache directory is available"
  fi
fi

cache_dir="${data_dir}/bin"
cached_bin="${cache_dir}/rebar-${version}"

if [ -f "$cached_bin" ] && [ -x "$cached_bin" ]; then
  if [ "$#" -gt 0 ]; then
    exec "$cached_bin" "$@"
  else
    exec "$cached_bin"
  fi
fi

# 5. Locate pinned SHA-256 checksum before attempting download.
asset_name="rebar-${version}-${target}"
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
repo="${REBAR_REPO:-jonpage0/rebar}"
if [ -n "${REBAR_RELEASE_BASE_URL:-}" ]; then
  base_url="${REBAR_RELEASE_BASE_URL%/}"
else
  base_url="https://github.com/${repo}/releases/download/v${version}"
fi
download_url="${base_url}/${asset_name}"

mkdir -p -- "$cache_dir"
tmp_file="${cache_dir}/.rebar-${version}.$$.tmp"
trap 'if [ -n "${tmp_file:-}" ]; then rm -f -- "$tmp_file"; fi' EXIT HUP INT TERM

download_private_release_asset() {
  # Support private GitHub Releases via authenticated `gh` CLI or GH_TOKEN/GITHUB_TOKEN API.
  token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
  if command -v gh >/dev/null 2>&1 && { [ -n "$token" ] || gh auth status >/dev/null 2>&1; }; then
    gh release download "v${version}" \
      --repo "$repo" \
      --pattern "$asset_name" \
      --output "$tmp_file" \
      --clobber >&2
    return $?
  fi
  if [ -n "$token" ] && command -v curl >/dev/null 2>&1; then
    meta_file="${cache_dir}/.rebar-${version}.$$.meta.json"
    curl -fsSL --retry 3 \
      -H "Authorization: Bearer ${token}" \
      -H "Accept: application/vnd.github+json" \
      -H "X-GitHub-Api-Version: 2022-11-28" \
      --output "$meta_file" \
      "https://api.github.com/repos/${repo}/releases/tags/v${version}" >&2 || {
        rm -f -- "$meta_file"
        return 1
      }
    asset_api_url=$(awk -v name="$asset_name" '
      /"url":[[:space:]]*"https:\/\/api\.github\.com\/repos\/[^"]*\/releases\/assets\/[0-9]+"/ {
        u = $0; sub(/.*"url":[[:space:]]*"/, "", u); sub(/".*/, "", u); last_url = u
      }
      /"name":[[:space:]]*"/ {
        n = $0; sub(/.*"name":[[:space:]]*"/, "", n); sub(/".*/, "", n)
        if (n == name && last_url != "") { print last_url; exit }
      }
    ' "$meta_file")
    rm -f -- "$meta_file"
    [ -n "$asset_api_url" ] || return 1
    curl -fsSL --retry 3 \
      -H "Authorization: Bearer ${token}" \
      -H "Accept: application/octet-stream" \
      -H "X-GitHub-Api-Version: 2022-11-28" \
      --output "$tmp_file" \
      "$asset_api_url" >&2
    return $?
  fi
  return 1
}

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
    downloaded=0
    if [ -z "${REBAR_RELEASE_BASE_URL:-}" ] && { [ -n "${GH_TOKEN:-${GITHUB_TOKEN:-}}" ] || { command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; }; }; then
      if download_private_release_asset; then
        downloaded=1
      fi
    fi
    if [ "$downloaded" -eq 0 ]; then
      if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --output "$tmp_file" "$download_url" >&2
      elif command -v wget >/dev/null 2>&1; then
        wget -qO "$tmp_file" "$download_url" >&2
      else
        die "neither curl nor wget is available to download ${download_url}"
      fi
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
