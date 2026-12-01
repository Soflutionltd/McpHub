#!/bin/bash
# McpHub quick install: macOS (Apple Silicon and Intel) and Linux (x64 and arm64, servers included).
#   curl -fsSL https://raw.githubusercontent.com/Soflutionltd/McpHub/main/get.sh | bash
# Pin a version:  curl -fsSL .../get.sh | MCPHUB_VERSION=v5.9.0 bash
set -euo pipefail

REPO="Soflutionltd/McpHub"
VERSION="${MCPHUB_VERSION:-latest}"
INSTALL_DIR="${MCPHUB_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)/$(uname -m)" in
  Darwin/*) ASSET="McpHub-macos-universal.tar.gz" ;;
  Linux/x86_64|Linux/amd64) ASSET="McpHub-linux-amd64.tar.gz" ;;
  Linux/aarch64|Linux/arm64) ASSET="McpHub-linux-arm64.tar.gz" ;;
  *)
    echo "No prebuilt binary for $(uname -s) $(uname -m). Build it: git clone https://github.com/$REPO && cd McpHub && cargo build --release"
    exit 1 ;;
esac

if [ "$VERSION" = "latest" ]; then
  BASE="https://github.com/$REPO/releases/latest/download"
else
  BASE="https://github.com/$REPO/releases/download/$VERSION"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading McpHub ($VERSION, $ASSET)..."
curl -fsSL "$BASE/$ASSET" -o "$TMP/$ASSET"
if ! curl -fsSL "$BASE/$ASSET.sha256" -o "$TMP/$ASSET.sha256"; then
  echo "No checksum published for $ASSET: refusing to install an unverified binary." >&2
  exit 1
fi
echo "Verifying checksum..."
if command -v sha256sum >/dev/null; then
  (cd "$TMP" && sha256sum -c "$ASSET.sha256" >/dev/null)
else
  (cd "$TMP" && shasum -a 256 -c "$ASSET.sha256" >/dev/null)
fi

tar -xzf "$TMP/$ASSET" -C "$TMP"
mkdir -p "$INSTALL_DIR"
install -m 755 "$TMP/McpHub" "$INSTALL_DIR/McpHub"
if [ "$(uname -s)" = "Darwin" ]; then
  xattr -d com.apple.quarantine "$INSTALL_DIR/McpHub" 2>/dev/null || true
fi

# The Node client of the agents (Claude Code, Cursor, Claude Desktop), in its fixed location.
# Its checksum is read from the release manifest; without it the daemon installs the client itself.
CLIENT_DIR="$HOME/.McpHub/client"
CLIENT="mcphub-client.mjs"
if curl -fsSL "$BASE/latest.json" -o "$TMP/latest.json" && curl -fsSL "$BASE/$CLIENT" -o "$TMP/$CLIENT"; then
  CLIENT_SUM="$(tr -d ' \n' < "$TMP/latest.json" | sed -n "s/.*\"$CLIENT\":\"\([0-9a-fA-F]\{64\}\)\".*/\1/p")"
  CLIENT_VERSION="$(tr -d ' \n' < "$TMP/latest.json" | sed -n 's/.*"version":"\([0-9.]*\)".*/\1/p')"
  if command -v sha256sum >/dev/null; then
    ACTUAL_SUM="$(sha256sum "$TMP/$CLIENT" | cut -d' ' -f1)"
  else
    ACTUAL_SUM="$(shasum -a 256 "$TMP/$CLIENT" | cut -d' ' -f1)"
  fi
  if [ -n "$CLIENT_SUM" ] && [ -n "$CLIENT_VERSION" ] && [ "$CLIENT_SUM" = "$ACTUAL_SUM" ]; then
    mkdir -p "$CLIENT_DIR"
    install -m 644 "$TMP/$CLIENT" "$CLIENT_DIR/$CLIENT"
    printf '%s' "$CLIENT_VERSION" > "$CLIENT_DIR/version"
  else
    echo "Node client not installed (checksum not confirmed): the daemon installs it at its first start." >&2
  fi
else
  echo "Node client not downloaded: the daemon installs it at its first start." >&2
fi

echo ""
echo "McpHub installed: $INSTALL_DIR/McpHub"
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) echo "Add it to your PATH:  echo 'export PATH=\"$INSTALL_DIR:\$PATH\"' >> ~/.$(basename "${SHELL:-bash}")rc" ;;
esac
if [ "$(uname -s)" = "Linux" ] && ! command -v bwrap >/dev/null; then
  echo ""
  echo "Sandbox: install bubblewrap so servers run isolated from your keys and secrets:"
  echo "  sudo apt install bubblewrap    # or: dnf install bubblewrap / apk add bubblewrap"
fi
echo ""
echo "Next steps:"
echo "  1. $INSTALL_DIR/McpHub setup    # starts McpHub at login and adds it to Claude Code, Cursor and the Claude desktop app"
echo "     (--dry-run only shows the changes; each settings file gets a backup). Then restart those apps."
echo "  2. McpHub dashboard    # Library tab: add servers from the official MCP Registry, or ask your agent to"
echo "  Another editor: {\"command\": \"$INSTALL_DIR/McpHub\", \"args\": [\"client\"]} (needs Node 20 or later),"
echo "     or, without Node, http://127.0.0.1:24680/mcp (token in ~/.McpHub/auth-token)"
echo "  Updates install themselves once the daemon runs (signed releases; opt out with \"autoUpdate\": false in settings)."
echo "  Moving from another machine?  McpHub sync export file --secrets   then   McpHub sync import file --secrets"
