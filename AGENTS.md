# AGENTS.md

You are an agent. Pick the line that matches your job:

- **Using Spokes** (calling its MCP tools, or helping a human install and connect it): read [`docs/AGENTS.md`](docs/AGENTS.md). It covers every tool, the workflow, the no-delete rules, search tactics and examples.
- **Changing this repo's code:** read [`docs/reference.md`](docs/reference.md) (tool behaviour, configuration, JSON API, Development and Layout sections) and [`docs/spec.md`](docs/spec.md). Turn on the version hooks (`git config core.hooksPath .githooks`); `main` takes changes only through pull requests with `ci` green. Never add an operation that deletes user content.
