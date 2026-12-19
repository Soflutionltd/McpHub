#!/bin/bash
# McpHub install script
set -e

INSTALL_DIR="$HOME/.local/bin"
cd "$(dirname "$0")"
make install-bin

echo "✓ McpHub installed to $INSTALL_DIR/McpHub"

echo ""

CACHE_FILE="$HOME/.McpHub/schema-cache.json"
if [ ! -f "$CACHE_FILE" ]; then
    echo "Cache not found. Generating cache..."
    "$INSTALL_DIR/McpHub" generate
else
    echo "✓ Cache already exists."
fi

echo ""
read -p "Do you want to install the auto-start daemon (McpHub install)? [y/N] " -n 1 -r
echo
if [[ $REPLY =~ ^[Yy]$ ]]; then
    "$INSTALL_DIR/McpHub" install
fi

echo ""
echo "========================================="
echo "✅ McpHub installation complete!"
echo "========================================="
echo "Add this to your agent's MCP settings (Cursor: ~/.cursor/mcp.json):"
echo ""
cat <<EOF
{
  "mcpServers": {
    "McpHub": { "command": "$INSTALL_DIR/McpHub", "args": ["client"] }
  }
}
EOF
echo ""
echo "Or, for a client that speaks Streamable HTTP, straight to the daemon:"
echo ""

cat <<EOF
{
  "mcpServers": {
    "McpHub": {
      "url": "http://127.0.0.1:24680/sse",
      "headers": {
        "Authorization": "Bearer <your-token>"
      }
    }
  }
}
EOF
echo ""
echo "Done. Restart Cursor to pick up the new settings."
