# Plugin catalog

The dashboard groups **Plugins**, **Skills**, **MCP**, **Rules** and **Guardrails** by category. The category vocabulary is shared. Each section stores its own assignments. Moving an item between categories never grants access.

A plugin switch in **Catalog** sets the default for all apps and projects, including future clients. **Settings > Plugin overrides** changes the behavior for an app, a project, or their combination. Reset removes the specific exception. For an incoming request, McpHub uses the first matching setting in this order.

1. The current directory and app, then the current directory for all apps.
2. Each parent directory in the same order, nearest first.
3. The app across all projects.
4. The global default, enabled if unset.

McpHub uses the canonical workspace path when available. A client that supplies no project context uses the app and global settings. A client with no recognized identity still inherits project and global settings. These hints select preferences only. Existing tool permissions, tenant restrictions and confirmation rules still apply. The protected guardrail plugin has no switch.

## Delivery and limits

The source of a managed plugin stays in the hub's agents folder. Synchronization prepares a marketplace copy in `plugins/.delivered`. Native shortcuts request the original instructions through `mcphub_call` on server `mcphub`, tool `skill_read`. Examples include `kit:audit`, `kit:agent:expert` and `kit:cursor:audit`. A disabled plugin is filtered from search, lists and direct reads. A client may still display a shortcut after deactivation.

Supported command hooks use a local McpHub adapter. It checks the original hook file digest, event and plugin preference before forwarding the event. An edited hook definition requires synchronization. Clients must load the adapter and emit the event. A client with MCP alone can discover instructions but cannot trigger lifecycle events it never reports.

The switch covers managed skills, agent instructions and relayed hooks. It does not remove independent native installations, control inline manifest hooks or disable native commands. MCP servers have their own settings. Supported remote servers are imported disabled. Local commands and custom authentication stay with the native plugin. Legacy installations explicitly configured for native server delivery can retain native skills until a switch is configured.

After updating McpHub, sync managed plugins and reload clients that cache local plugins. A current delivery stamp verifies the hub copy, not the contents of a third-party cache.

## Regression checks

The Rust workspace tests cover the dashboard API, discovery, direct reads, command forwarding, stale adapter detection and Cursor migration. The browser test in `scripts/test-dashboard-catalogue.mjs` uses Playwright Core with Chromium and isolated HTTP fixtures. It checks English and French, narrow screens, category changes, global switches, app exceptions, combined exceptions and reset. Set `MCPHUB_SHOTS=1` to capture the fixture screens in the test working directory.
