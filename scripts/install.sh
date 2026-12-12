#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/install.sh [--dest <path>] [--offline] [-h|--help]

Builds the release rsy-linear CLI binary and installs the rsy-linear Antigravity plugin.

Options:
  --dest <path>  Install destination (default: ~/.gemini/config/plugins/rsy-linear)
  --offline      Pass --offline to cargo build --release
  -h, --help     Show this help message
EOF
}

normalize_abs_path() {
  local raw="$1"
  local -a parts=()
  local -a stack=()
  local part
  IFS='/' read -r -a parts <<< "$raw"
  for part in ${parts[@]+"${parts[@]}"}; do
    case "$part" in
      ""|".")
        continue
        ;;
      "..")
        if (( ${#stack[@]} > 0 )); then
          unset 'stack[${#stack[@]}-1]'
        fi
        ;;
      *)
        stack+=("$part")
        ;;
    esac
  done

  if (( ${#stack[@]} == 0 )); then
    printf '/\n'
  else
    local IFS='/'
    printf '/%s\n' "${stack[*]}"
  fi
}

resolve_target_dir() {
  local -a meta_args=(metadata --format-version 1 --no-deps)
  if (( OFFLINE == 1 )); then
    meta_args+=(--offline)
  fi

  local meta_json=""
  if meta_json="$(CDPATH= cd -- "$REPO_ROOT" && cargo "${meta_args[@]}" 2>/dev/null)"; then
    local parsed=""
    if command -v python3 >/dev/null 2>&1; then
      parsed="$(printf '%s' "$meta_json" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("target_directory", ""))' 2>/dev/null || true)"
    elif command -v jq >/dev/null 2>&1; then
      parsed="$(printf '%s' "$meta_json" | jq -r '.target_directory // empty' 2>/dev/null || true)"
    else
      parsed="$(printf '%s' "$meta_json" | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -n 1 || true)"
    fi
    if [[ -n "$parsed" ]]; then
      printf '%s\n' "$parsed"
      return 0
    fi
  fi

  if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    if [[ "$CARGO_TARGET_DIR" == /* ]]; then
      normalize_abs_path "$CARGO_TARGET_DIR"
    else
      normalize_abs_path "${REPO_ROOT}/${CARGO_TARGET_DIR}"
    fi
  else
    printf '%s/target\n' "$REPO_ROOT"
  fi
}

DEST=""
DEST_SET=0
OFFLINE=0

while (( $# > 0 )); do
  case "$1" in
    --dest)
      if (( $# < 2 )); then
        echo "error: --dest requires a path argument" >&2
        usage >&2
        exit 1
      fi
      DEST="$2"
      DEST_SET=1
      shift 2
      ;;
    --dest=*)
      DEST="${1#--dest=}"
      DEST_SET=1
      shift
      ;;
    --offline)
      OFFLINE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if (( DEST_SET == 0 )); then
  if [[ -z "${HOME:-}" ]]; then
    echo "error: HOME is unset and --dest was not provided" >&2
    exit 1
  fi
  DEST="${HOME}/.gemini/config/plugins/rsy-linear"
fi

if [[ -z "${DEST//[[:space:]]/}" ]]; then
  echo "error: destination path must not be empty" >&2
  exit 1
fi

case "$DEST" in
  "~")
    if [[ -z "${HOME:-}" ]]; then
      echo "error: cannot expand ~ because HOME is unset" >&2
      exit 1
    fi
    DEST="$HOME"
    ;;
  "~/"*)
    if [[ -z "${HOME:-}" ]]; then
      echo "error: cannot expand ~/ because HOME is unset" >&2
      exit 1
    fi
    DEST="${HOME}/${DEST#~/}"
    ;;
esac

if [[ "$DEST" != /* ]]; then
  DEST="${PWD}/${DEST}"
fi
DEST="$(normalize_abs_path "$DEST")"

REPO_ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
REPO_ROOT_NORM="$(normalize_abs_path "$REPO_ROOT")"
PLUGIN_SRC="${REPO_ROOT}/plugin"
PLUGIN_SRC_NORM="$(normalize_abs_path "$PLUGIN_SRC")"

if [[ ! -d "$PLUGIN_SRC" ]]; then
  echo "error: plugin source directory not found: ${PLUGIN_SRC}" >&2
  exit 1
fi

if [[ "$DEST" == "/" ]]; then
  echo "error: refusing to install into filesystem root: ${DEST}" >&2
  exit 1
fi

if [[ -n "${HOME:-}" ]]; then
  HOME_NORM="$(normalize_abs_path "$HOME")"
  if [[ "$DEST" == "$HOME_NORM" ]]; then
    echo "error: refusing to install directly into home directory: ${DEST}" >&2
    exit 1
  fi
fi

if [[ "$DEST" == "$REPO_ROOT_NORM" || "$REPO_ROOT_NORM" == "$DEST"/* ]]; then
  echo "error: refusing to install into repository root or an ancestor of the repository: ${DEST}" >&2
  exit 1
fi

if [[ "$DEST" == "$PLUGIN_SRC_NORM" || "$DEST" == "$PLUGIN_SRC_NORM"/* ]]; then
  echo "error: refusing to install inside plugin source directory: ${DEST}" >&2
  exit 1
fi

CARGO_ARGS=(build --release)
if (( OFFLINE == 1 )); then
  CARGO_ARGS+=(--offline)
fi

echo "Building rsy-linear (release)..."
(CDPATH= cd -- "$REPO_ROOT" && cargo "${CARGO_ARGS[@]}")

TARGET_DIR="$(resolve_target_dir)"
BUILT_BIN="${TARGET_DIR}/release/rsy-linear"
if [[ ! -f "$BUILT_BIN" ]]; then
  echo "error: expected compiled binary at: ${BUILT_BIN}" >&2
  exit 1
fi

rm -rf "$DEST"
mkdir -p "$DEST"
cp -R "${PLUGIN_SRC}/." "${DEST}/"
mkdir -p "${DEST}/bin"
rm -f "${DEST}/bin/.gitkeep"
cp "$BUILT_BIN" "${DEST}/bin/rsy-linear"
chmod 0755 "${DEST}/bin/rsy-linear"

if [[ ! -x "${DEST}/bin/rsy-linear" ]]; then
  echo "error: installed binary is not executable: ${DEST}/bin/rsy-linear" >&2
  exit 1
fi

echo "Installed rsy-linear plugin to: ${DEST}"
echo "Installed CLI binary to: ${DEST}/bin/rsy-linear"
