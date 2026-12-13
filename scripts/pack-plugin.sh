#!/bin/sh
# Pure POSIX packaging script for rebar Antigravity plugins (zero Bun dependency).
set -eu

usage() {
  cat >&2 <<'EOF'
Usage:
  pack-plugin.sh --offline <target> <binary_path> [options]
  pack-plugin.sh --universal <checksums_file> [options]

Modes:
  --offline <target> <binary_path>   Build dist/rebar-<version>-<target>.zip
                                     with bundled native bin/rebar + bin/launch.sh.
  --universal <checksums_file>       Build dist/rebar-<version>-universal.zip
                                     (bin/launch.sh + pinned checksums.sha256) and
                                     dist/marketplace.json with pinned zip sha256.

Options:
  --version <version>                Override plugin version (default: packaging/plugin.json)
  --repo <owner/repo>                Override GitHub repo slug (default: $REBAR_REPO or jonpage0/rebar)
  --dist-dir <dir>                   Output directory for archives & marketplace.json (default: <repo>/dist)
  --out-dir <dir>                    Also copy the assembled plugin directory to <dir>
  --validate-marketplace             Also run `agy plugin validate --strict` on marketplace.json
                                     (fetches the release ZIP URL; use post-release or with a local URL)
  --skip-validate                    Skip running `agy plugin validate --strict`
  -h, --help                         Show this help message
EOF
}

die() {
  printf 'pack-plugin.sh: error: %s\n' "$*" >&2
  exit 1
}

compute_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print tolower($1)}'
  else
    die "neither sha256sum nor shasum is available to compute SHA-256"
  fi
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)

mode=""
target=""
binary_path=""
checksums_file=""
version="${REBAR_VERSION:-}"
repo="${REBAR_REPO:-jonpage0/rebar}"
dist_dir="${repo_root}/dist"
out_dir=""
skip_validate=0
validate_marketplace=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --offline)
      [ -z "$mode" ] || die "specify either --offline or --universal, not both"
      [ "$#" -ge 3 ] || die "--offline requires <target> and <binary_path>"
      mode="offline"
      target="$2"
      binary_path="$3"
      shift 3
      ;;
    --universal)
      [ -z "$mode" ] || die "specify either --offline or --universal, not both"
      [ "$#" -ge 2 ] || die "--universal requires <checksums_file>"
      mode="universal"
      checksums_file="$2"
      shift 2
      ;;
    --version)
      [ "$#" -ge 2 ] || die "--version requires a value"
      version="$2"
      shift 2
      ;;
    --repo)
      [ "$#" -ge 2 ] || die "--repo requires a value"
      repo="$2"
      shift 2
      ;;
    --dist-dir)
      [ "$#" -ge 2 ] || die "--dist-dir requires a value"
      dist_dir="$2"
      shift 2
      ;;
    --out-dir)
      [ "$#" -ge 2 ] || die "--out-dir requires a value"
      out_dir="$2"
      shift 2
      ;;
    --validate-marketplace)
      validate_marketplace=1
      shift
      ;;
    --skip-validate)
      skip_validate=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1"
      ;;
  esac
done

[ -n "$mode" ] || { usage; exit 2; }

template_manifest="${repo_root}/packaging/plugin.json"
template_launcher="${repo_root}/packaging/bin/launch.sh"
template_logo="${repo_root}/packaging/assets/logo.svg"
rules_src="${repo_root}/rules/rebar.md"
skill_src="${repo_root}/skills/rebar/SKILL.md"
readme_src="${repo_root}/README.md"

[ -f "$template_manifest" ] || die "missing ${template_manifest}"
[ -f "$template_launcher" ] || die "missing ${template_launcher}"
[ -f "$template_logo" ] || die "missing ${template_logo}"
[ -f "$rules_src" ] || die "missing ${rules_src}"
[ -f "$skill_src" ] || die "missing ${skill_src}"
[ -f "$readme_src" ] || die "missing ${readme_src}"

if [ -z "$version" ]; then
  version=$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$template_manifest" | head -n 1)
fi
case "$version" in
  ""|*[!A-Za-z0-9._+-]*)
    die "invalid version: '${version}'"
    ;;
esac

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

if [ "$mode" = "offline" ]; then
  case "$target" in
    ""|*[!A-Za-z0-9._-]*)
      die "invalid target name: '${target}'"
      ;;
  esac
  [ -f "$binary_path" ] || die "binary not found: ${binary_path}"
else
  [ -f "$checksums_file" ] || die "checksums file not found: ${checksums_file}"
  [ -s "$checksums_file" ] || die "checksums file is empty: ${checksums_file}"
fi

command -v zip >/dev/null 2>&1 || die "zip command is required to build plugin archives"

mkdir -p -- "$dist_dir"
dist_dir=$(CDPATH= cd -- "$dist_dir" && pwd)

stage=""
cleanup() {
  if [ -n "${stage:-}" ] && [ -d "$stage" ]; then
    rm -rf -- "$stage"
  fi
}
trap cleanup EXIT HUP INT TERM

stage=$(mktemp -d "${dist_dir}/.pack.XXXXXX")
plugin_dir="${stage}/rebar"
mkdir -p -- "${plugin_dir}/assets" "${plugin_dir}/bin" "${plugin_dir}/rules" "${plugin_dir}/skills/rebar"

# Write plugin.json
cat > "${plugin_dir}/plugin.json" <<EOF
{
  "\$schema": "https://antigravity.google/schemas/v1/plugin.json",
  "name": "rebar",
  "displayName": "Rebar",
  "version": "${version}",
  "description": "Structural Rust reinforcement for AI coding agents: persistent Python and JavaScript kernels, snapshot-verified block edits with transactional undo, LSP navigation and blast-radius impact analysis, AST search, and previewable refactors.",
  "logo": "assets/logo.svg",
  "author": {
    "name": "Jon Page"
  },
  "repository": "https://github.com/${repo}",
  "homepage": "https://rebar.fm"
}
EOF

# Write mcp_config.json (all 10 lean tool schemas eager at session start, paired with compact 4-line routing rules).
# Antigravity expands ${PLUGIN_ROOT} in "args" (not "command"), so both offline
# and universal packages invoke /bin/sh "${PLUGIN_ROOT}/bin/launch.sh"; in
# offline packages launch.sh immediately execs the bundled bin/rebar with
# zero network access.
cat > "${plugin_dir}/mcp_config.json" <<'EOF'
{
  "mcpServers": {
    "tools": {
      "command": "/bin/sh",
      "args": [
        "${PLUGIN_ROOT}/bin/launch.sh"
      ],
      "tools": {
        "open_workspace": {
          "eager": true
        },
        "close_workspace": {
          "eager": true
        },
        "lsp": {
          "eager": true
        },
        "lsp_rename": {
          "eager": true
        },
        "ast_grep": {
          "eager": true
        },
        "ast_edit": {
          "eager": true
        },
        "eval": {
          "eager": true
        },
        "snapshot_read": {
          "eager": true
        },
        "block_edit": {
          "eager": true
        },
        "undo": {
          "eager": true
        }
      }
    }
  }
}
EOF

if [ "$repo" = "jonpage0/rebar" ]; then
  cp -- "$template_launcher" "${plugin_dir}/bin/launch.sh"
else
  sed "s|jonpage0/rebar|${repo}|g" "$template_launcher" > "${plugin_dir}/bin/launch.sh"
fi
chmod 0755 "${plugin_dir}/bin/launch.sh"

if [ "$mode" = "offline" ]; then
  cp -- "$binary_path" "${plugin_dir}/bin/rebar"
  chmod 0755 "${plugin_dir}/bin/rebar"
  output="${dist_dir}/rebar-${version}-${target}.zip"
else
  cp -- "$checksums_file" "${plugin_dir}/checksums.sha256"
  output="${dist_dir}/rebar-${version}-universal.zip"
fi

cp -- "$template_logo" "${plugin_dir}/assets/logo.svg"
cp -- "$rules_src" "${plugin_dir}/rules/AGENTS.md"
cp -- "$skill_src" "${plugin_dir}/skills/rebar/SKILL.md"
cp -- "$readme_src" "${plugin_dir}/README.md"

# Locate agy CLI for strict validation when enabled.
agy_bin=""
if [ "$skip_validate" -eq 0 ]; then
  agy_bin="${AGY_BIN:-}"
  if [ -z "$agy_bin" ] && command -v agy >/dev/null 2>&1; then
    agy_bin="agy"
  fi
  if [ -n "$agy_bin" ]; then
    "$agy_bin" plugin validate --strict "$plugin_dir" >&2
  else
    printf 'pack-plugin.sh: note: agy not found on PATH; skipping `agy plugin validate --strict`\n' >&2
  fi
fi

# Optionally export the assembled plugin directory.
if [ -n "$out_dir" ]; then
  out_dir="${out_dir%/}"
  case "$out_dir" in
    ""|/|.|..) die "refusing unsafe --out-dir: ${out_dir}" ;;
  esac
  rm -rf -- "$out_dir"
  mkdir -p -- "$(dirname -- "$out_dir")"
  cp -R -- "$plugin_dir" "$out_dir"
fi

archive="${stage}/$(basename -- "$output")"
(
  cd -- "$stage"
  zip -X -q -r "$archive" "rebar"
)
mv -f -- "$archive" "$output"

# In universal mode, emit a strict-validated marketplace.json referencing the
# released universal ZIP URL and its pinned 64-hex SHA-256.
if [ "$mode" = "universal" ]; then
  zip_sha256=$(compute_sha256 "$output")
  case "$zip_sha256" in
    ""|*[!0-9a-f]*)
      die "failed to compute valid SHA-256 for ${output}"
      ;;
  esac
  if [ "${#zip_sha256}" -ne 64 ]; then
    die "unexpected SHA-256 length for ${output}: ${zip_sha256}"
  fi

  if [ -n "${REBAR_RELEASE_BASE_URL:-}" ]; then
    release_base_url="${REBAR_RELEASE_BASE_URL%/}"
  else
    release_base_url="https://github.com/${repo}/releases/download/v${version}"
  fi
  case "$release_base_url" in
    *\"*|*\\*)
      die "invalid REBAR_RELEASE_BASE_URL: '${release_base_url}'"
      ;;
  esac

  marketplace_tmp="${stage}/marketplace.json"
  marketplace_out="${dist_dir}/marketplace.json"
  cat > "$marketplace_tmp" <<EOF
{
  "name": "rebar",
  "interface": {
    "displayName": "Rebar"
  },
  "plugins": [
    {
      "name": "rebar",
      "version": "${version}",
      "description": "Structural Rust reinforcement for AI coding agents: persistent Python and JavaScript kernels, snapshot-verified block edits with transactional undo, LSP navigation and blast-radius impact analysis, AST search, and previewable refactors.",
      "source": {
        "url": "${release_base_url}/$(basename -- "$output")",
        "sha256": "${zip_sha256}"
      },
      "policy": {
        "installation": "AVAILABLE"
      }
    }
  ]
}
EOF
  if [ "$validate_marketplace" -eq 1 ] && [ "$skip_validate" -eq 0 ] && [ -n "$agy_bin" ]; then
    "$agy_bin" plugin validate --strict "$marketplace_tmp" >&2
  fi
  mv -f -- "$marketplace_tmp" "$marketplace_out"
  printf 'pack-plugin.sh: wrote %s\n' "$marketplace_out" >&2
fi

printf '%s\n' "$output"
