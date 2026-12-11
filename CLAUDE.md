See [AGENTS.md](AGENTS.md).

## Factory
- Check: `cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked`
- Run: `SPOKES_BIND=127.0.0.1:8787 SPOKES_DB_PATH=data/spokes.db cargo run --release`
- Deploy: kdev3/spokes in the stacks repo (`ghcr.io/ogl33t/spokes:sha-<7>`, service `spokes`; the same stack also pins spokes-view, leave that line alone)
- Live: https://spokes.ogl33t.com (behind Cloudflare Access); LAN, unauthenticated: http://kdev3:10050
- Smoke: `curl -fsS http://kdev3:10050/health`, then an MCP `initialize` + `tools/list` POST to http://kdev3:10050/mcp shows the expected tools and `serverInfo.version` matches the release
- Database: none (SQLite in the stack's `./data` bind mount on kdev3, with backups there)
- Exposed: yes (Cloudflare tunnel)
- Data: protected (Brandon's live to-do tree; a schema change makes rollback a restore, so it comes to Brandon first)
