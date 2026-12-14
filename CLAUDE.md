See [AGENTS.md](AGENTS.md).

## Factory
- Check: `cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked`
- Run: `SPOKES_BIND=127.0.0.1:8787 SPOKES_DB_PATH=data/spokes.db cargo run --release`
- Deploy: kdev3/spokes in the stacks repo (`ghcr.io/ogl33t/spokes:sha-<7>`, service `spokes`; the same stack also pins spokes-view, leave that line alone)
- Live: https://spokes.ogl33t.com (`/mcp`, `/oauth/*` and `/.well-known/*` go to Spokes, which guards `/mcp` itself; the rest is spokes-view behind its Google sign-in); LAN, unauthenticated: http://kdev3:10050
- Smoke: `SPOKES_VERIFY_HOST=https://spokes.ogl33t.com scripts/verify http://kdev3:10050` (health, MCP `initialize` + `tools/list` with the expected tools, `serverInfo.version` matching `Cargo.toml`; add `SPOKES_VERIFY_PUBLIC_URL` and `SPOKES_MCP_TOKEN` to check the public listener, and `SPOKES_VERIFY_ISSUER=https://spokes.ogl33t.com` for Google sign-in there; `SPOKES_VERIFY_HOST` checks that the public host refuses `/mcp` and `/api/tree` without credentials)
- Database: none (SQLite in the stack's `./data` bind mount on kdev3, with backups there; Google sign-in keeps its own `auth.db` beside it, disposable: deleting it signs every connector out)
- Exposed: yes (Cloudflare tunnel)
- Data: protected (Brandon's live to-do tree; a schema change makes rollback a restore, so it comes to Brandon first)
