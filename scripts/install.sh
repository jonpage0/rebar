#!/bin/sh
# Standalone POSIX installer for rebar GitHub Releases (supports private & public repos).
# Downloads the matching prebuilt binary, verifies its SHA-256 against checksums.sha256,
# installs to ~/.local/bin/rebar (or --bin-dir), and runs `rebar install`.
set -eu

log() {
  printf 'rebar-install: %s\n' "$*" >&2
}

die() {
  printf 'rebar-install: error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat >&2 <<'EOF'
Usage:
  install.sh [options] [-- <rebar install args...>]

Options:
  --version <tag|latest>   Release tag or version to install (default: latest; e.g. v0.4.0 or 0.4.0)
  --repo <owner/repo>      GitHub repository slug (default: $REBAR_REPO or jonpage0/rebar)
  --bin-dir <dir>          Directory for the rebar binary (default: $REBAR_BIN_DIR or ~/.local/bin)
  --binary-only            Only install the rebar binary; skip running `rebar install`
  --dry-run                Download and verify the binary, then run `rebar install --dry-run`
  -h, --help               Show this help message

Private repository authentication:
  Uses `gh` CLI automatically when logged in (`gh auth status`), or `GH_TOKEN` / `GITHUB_TOKEN`
  via the GitHub Releases API when `gh` is unavailable.
EOF
}

repo="${REBAR_REPO:-jonpage0/rebar}"
requested_version="${REBAR_VERSION:-latest}"
bin_dir="${REBAR_BIN_DIR:-${HOME}/.local/bin}"
binary_only=0
dry_run=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || die "--version requires a value"
      requested_version="$2"
      shift 2
      ;;
    --repo)
      [ "$#" -ge 2 ] || die "--repo requires a value"
      repo="$2"
      shift 2
      ;;
    --bin-dir)
      [ "$#" -ge 2 ] || die "--bin-dir requires a value"
      bin_dir="$2"
      shift 2
      ;;
    --binary-only|--no-configure)
      binary_only=1
      shift
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    *)
      die "unknown option: $1 (pass extra rebar install flags after '--')"
      ;;
  esac
done

case "$repo" in
  */*)
    case "$repo" in
      *[!A-Za-z0-9._/-]*|/*|*/|*//*)
        die "invalid repository slug (expected owner/repo): '${repo}'"
        ;;
    esac
    ;;
  *)
    die "invalid repository slug (expected owner/repo): '${repo}'"
    ;;
esac

# Detect host OS and architecture.
if [ -n "${REBAR_TARGET:-}" ]; then
  target="$REBAR_TARGET"
else
  uname_s=$(uname -s)
  uname_m=$(uname -m)
  case "$uname_s" in
    Darwin) os="darwin" ;;
    Linux)  os="linux" ;;
    *)      die "unsupported OS: ${uname_s} (supported: darwin-arm64, darwin-x64, linux-x64, linux-arm64)" ;;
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

compute_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print tolower($1)}'
  else
    die "neither sha256sum nor shasum is available to verify SHA-256"
  fi
}

lookup_sha256() {
  awk -v target="$1" '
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
  ' "$2"
}

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/rebar-install.XXXXXX")
cleanup() {
  if [ -n "${tmp_dir:-}" ] && [ -d "$tmp_dir" ]; then
    rm -rf -- "$tmp_dir"
  fi
}
trap cleanup EXIT HUP INT TERM

# Normalize requested version tag.
tag=""
version=""
if [ "$requested_version" != "latest" ]; then
  version="${requested_version#v}"
  case "$version" in
    ""|*[!A-Za-z0-9._+-]*)
      die "invalid version: '${requested_version}'"
      ;;
  esac
  tag="v${version}"
fi

token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
use_gh=0
if [ -z "${REBAR_RELEASE_BASE_URL:-}" ] && command -v gh >/dev/null 2>&1; then
  if [ -n "$token" ] || gh auth status >/dev/null 2>&1; then
    use_gh=1
  fi
fi

download_from_url() {
  url="$1"
  dest="$2"
  case "$url" in
    file://localhost/*)
      src="/${url#file://localhost/}"
      [ -f "$src" ] || die "asset not found at ${src}"
      cp -- "$src" "$dest"
      ;;
    file://*)
      src="${url#file://}"
      [ -f "$src" ] || die "asset not found at ${src}"
      cp -- "$src" "$dest"
      ;;
    *)
      if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --output "$dest" "$url"
      elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
      else
        die "neither curl nor wget is available"
      fi
      ;;
  esac
}

extract_json_tag() {
  sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$1" | head -n 1
}

extract_asset_api_url() {
  # Parse GitHub release JSON (pretty or compact) for asset API URL matching asset name.
  asset_target="$1"
  json_file="$2"
  if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
data = json.load(open(sys.argv[2]))
for asset in data.get("assets", []):
    if asset.get("name") == sys.argv[1]:
        print(asset.get("url", ""))
        break
' "$asset_target" "$json_file"
  else
    # POSIX awk fallback for GitHub API asset objects ("url": ".../releases/assets/ID", ..., "name": "NAME")
    awk -v name="$asset_target" '
      /"url":[[:space:]]*"https:\/\/api\.github\.com\/repos\/[^"]*\/releases\/assets\/[0-9]+"/ {
        u = $0
        sub(/.*"url":[[:space:]]*"/, "", u)
        sub(/".*/, "", u)
        last_url = u
      }
      /"name":[[:space:]]*"/ {
        n = $0
        sub(/.*"name":[[:space:]]*"/, "", n)
        sub(/".*/, "", n)
        if (n == name && last_url != "") {
          print last_url
          exit
        }
      }
    ' "$json_file"
  fi
}

checksums_path="${tmp_dir}/checksums.sha256"

if [ -n "${REBAR_RELEASE_BASE_URL:-}" ]; then
  [ -n "$version" ] || die "--version is required when using REBAR_RELEASE_BASE_URL"
  base_url="${REBAR_RELEASE_BASE_URL%/}"
  asset_name="rebar-${version}-${target}"
  bin_tmp="${tmp_dir}/${asset_name}"
  log "downloading ${asset_name} and checksums.sha256 from ${base_url}"
  download_from_url "${base_url}/checksums.sha256" "$checksums_path"
  download_from_url "${base_url}/${asset_name}" "$bin_tmp"
elif [ "$use_gh" -eq 1 ]; then
  if [ -z "$tag" ]; then
    tag=$(gh release view --repo "$repo" --json tagName --jq '.tagName' 2>/dev/null || true)
    [ -n "$tag" ] || die "could not find latest release in ${repo} via gh"
    version="${tag#v}"
  fi
  asset_name="rebar-${version}-${target}"
  bin_tmp="${tmp_dir}/${asset_name}"
  log "downloading ${asset_name} (${tag}) from ${repo} via gh"
  gh release download "$tag" \
    --repo "$repo" \
    --pattern "$asset_name" \
    --pattern "checksums.sha256" \
    --dir "$tmp_dir" \
    --clobber >&2
elif [ -n "$token" ]; then
  command -v curl >/dev/null 2>&1 || die "curl is required to download with GH_TOKEN/GITHUB_TOKEN"
  if [ -z "$tag" ]; then
    api_url="https://api.github.com/repos/${repo}/releases/latest"
  else
    api_url="https://api.github.com/repos/${repo}/releases/tags/${tag}"
  fi
  release_json="${tmp_dir}/release.json"
  log "fetching release metadata from ${api_url}"
  curl -fsSL --retry 3 \
    -H "Authorization: Bearer ${token}" \
    -H "Accept: application/vnd.github+json" \
    -H "X-GitHub-Api-Version: 2022-11-28" \
    --output "$release_json" \
    "$api_url"
  if [ -z "$tag" ]; then
    tag=$(extract_json_tag "$release_json")
    [ -n "$tag" ] || die "could not determine tag_name from GitHub API response"
    version="${tag#v}"
  fi
  asset_name="rebar-${version}-${target}"
  bin_tmp="${tmp_dir}/${asset_name}"
  checksums_api_url=$(extract_asset_api_url "checksums.sha256" "$release_json")
  asset_api_url=$(extract_asset_api_url "$asset_name" "$release_json")
  [ -n "$checksums_api_url" ] || die "release ${tag} is missing checksums.sha256"
  [ -n "$asset_api_url" ] || die "release ${tag} is missing asset ${asset_name}"
  log "downloading ${asset_name} (${tag}) via GitHub API"
  curl -fsSL --retry 3 \
    -H "Authorization: Bearer ${token}" \
    -H "Accept: application/octet-stream" \
    -H "X-GitHub-Api-Version: 2022-11-28" \
    --output "$checksums_path" \
    "$checksums_api_url"
  curl -fsSL --retry 3 \
    -H "Authorization: Bearer ${token}" \
    -H "Accept: application/octet-stream" \
    -H "X-GitHub-Api-Version: 2022-11-28" \
    --output "$bin_tmp" \
    "$asset_api_url"
else
  if [ -z "$tag" ]; then
    release_json="${tmp_dir}/release.json"
    if ! download_from_url "https://api.github.com/repos/${repo}/releases/latest" "$release_json" 2>/dev/null; then
      die "failed to fetch latest release for ${repo}; for a private repo, authenticate with \`gh auth login\` or set GH_TOKEN"
    fi
    tag=$(extract_json_tag "$release_json")
    [ -n "$tag" ] || die "could not determine latest release tag for ${repo}"
    version="${tag#v}"
  fi
  asset_name="rebar-${version}-${target}"
  bin_tmp="${tmp_dir}/${asset_name}"
  base_url="https://github.com/${repo}/releases/download/${tag}"
  log "downloading ${asset_name} (${tag}) from ${base_url}"
  if ! download_from_url "${base_url}/checksums.sha256" "$checksums_path" 2>/dev/null; then
    die "failed to download checksums.sha256 from ${base_url}; for a private repo, authenticate with \`gh auth login\` or set GH_TOKEN"
  fi
  download_from_url "${base_url}/${asset_name}" "$bin_tmp"
fi

# Verify SHA-256 checksum (fail closed).
[ -f "$checksums_path" ] || die "missing downloaded checksums.sha256"
[ -f "$bin_tmp" ] || die "missing downloaded binary ${asset_name}"

expected_sha=$(lookup_sha256 "$asset_name" "$checksums_path")
case "$expected_sha" in
  ""|*[!0-9a-f]*)
    die "missing or invalid SHA-256 entry for ${asset_name} in checksums.sha256"
    ;;
esac
if [ "${#expected_sha}" -ne 64 ]; then
  die "invalid SHA-256 length for ${asset_name}"
fi

actual_sha=$(compute_sha256 "$bin_tmp")
if [ "$actual_sha" != "$expected_sha" ]; then
  die "SHA-256 mismatch for ${asset_name}: expected ${expected_sha}, got ${actual_sha}"
fi
log "verified SHA-256 (${actual_sha}) for ${asset_name}"

if [ "$dry_run" -eq 1 ]; then
  chmod 0755 "$bin_tmp"
  log "dry-run: running verified binary with \`install --dry-run\` (not modifying ${bin_dir}/rebar)"
  if [ "$binary_only" -eq 1 ]; then
    "$bin_tmp" --version
  else
    "$bin_tmp" install --dry-run "$@"
  fi
  exit 0
fi

# Install binary atomically into bin_dir.
mkdir -p -- "$bin_dir"
staged_bin="${bin_dir}/.rebar.install.$$.tmp"
cp -- "$bin_tmp" "$staged_bin"
chmod 0755 "$staged_bin"
mv -f -- "$staged_bin" "${bin_dir}/rebar"
log "installed ${bin_dir}/rebar (${tag})"

warn_if_not_in_path() {
  case ":${PATH:-}:" in
    *":${bin_dir}:"*) ;;
    *)
      log "note: ${bin_dir} is not on your PATH; add it (e.g. export PATH=\"${bin_dir}:\$PATH\") to run \`rebar\` directly"
      ;;
  esac
}

if [ "$binary_only" -eq 1 ]; then
  "${bin_dir}/rebar" --version
  warn_if_not_in_path
  exit 0
fi

log "configuring detected coding-agent harnesses (\`${bin_dir}/rebar install\`)"
"${bin_dir}/rebar" install "$@"
warn_if_not_in_path
