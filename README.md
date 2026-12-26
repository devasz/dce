# dce

Hyper-optimized Linux-native Discord archive CLI, real-time SQLite FTS5 indexer, MCP server, and always-on AI Discord bot written in Rust.

## Highlights

- **Single native Linux binary** (~4.8 MiB release build, Rust Edition 2024, LTO + stripped, zero runtime dependencies beyond system `libsqlite3`).
- **Full Discord export engine**: `HtmlDark`, `HtmlLight`, `PlainText`, `Json`, and `Csv` with streaming writers, partition splitting, thread inclusion (`none`, `active`, `all`), message filter DSL, media downloading/reuse, and `%` output path templates.
- **Encrypted multi-account vault**: Argon2id + XChaCha20Poly1305 AEAD (`0600` permissions) via `dce account add|list|use|remove`. Tokens are never exposed to AI prompts, MCP tool outputs, or logs.
- **Active dual-plane indexing & SQLite FTS5 cache**:
  - Real-time Discord Gateway ingestion (`GUILD_CREATE` + `MESSAGE_CREATE`) into local SQLite FTS5 (`is_bot_copy = 1`).
  - Periodic background history & incremental delta sync for both the Scout bot plane and vault scraper accounts.
- **18-tool MCP server (`dce mcp-server`)**:
  - Discovery: `vault_list_accounts`, `discord_list_servers` (`discord_list_guilds`), `discord_list_channels`, `discord_list_threads`, `discord_list_dms`
  - Local FTS5 DB search: `discord_search_database`, `discord_bot_search_database`
  - Timeline & context: `discord_read_timeline` (`discord_read_messages`), `discord_read_context`
  - Live single-channel search & Scout bot plane: `discord_search_live`, `discord_bot_list_channels`, `discord_bot_list_threads_live`, `discord_bot_search_live`
  - Sync & export: `discord_search_messages`, `discord_export_channel`, `discord_export_guild`
- **Always-on ACP AI bot (`dce bot`)**: Connects to Discord Gateway and delegates archive queries/exports to a local ACP AI backend (`agy` / `claude`) over JSON-RPC stdio.

## Build & Install (Linux)

Requires Rust (Edition 2024) and system `libsqlite3` (`sqlite3` / `libsqlite3-dev`).

```bash
cargo build --release
install -Dm755 target/release/dce ~/.local/bin/dce
```

## Quick Start

```bash
# Register an account in the encrypted local vault
dce account add main

# List servers / channels
dce guilds
dce channels -g <GUILD_ID>

# Export a channel
dce export -c <CHANNEL_ID> -f HtmlDark

# Configure and run the always-on AI bot + active indexer
dce bot init
dce bot start --ai agy

# Run the stdio MCP server directly
dce mcp-server
```

## Tests

```bash
cargo test --release
```

## License

MIT
