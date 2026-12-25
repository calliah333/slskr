# Working on slskr

slskr is a Soulseek client daemon with a browser UI: `crates/soulseek` (Tokio wire protocol
library), `crates/slskr-types` (HTTP and live event types, shared with the UI),
`crates/slskr` (daemon: routes, services, SQLite), `crates/slskr-bin` (the executable, with
the UI embedded) and `crates/slskr-web` (Leptos UI).
[README.md](README.md) covers setup; [docs/API.md](docs/API.md) and
[docs/CONFIGURATION.md](docs/CONFIGURATION.md) are the user-facing references.

Run `scripts/check.sh` before you finish (`--ui` also builds the UI and
`target/debug/slskr`, and finds code only tests use). Its tests enforce the API and
configuration references, crate boundaries, JSON conventions, the UI design rules and doc
links, and each failure says what to change.

What the checks cannot judge:

- Stay wire-compatible with real Soulseek clients and servers: compare protocol changes
  with `ref/Soulseek.NET` and its tests (`scripts/fetch-refs.sh` clones it). `ref/slskd` is
  a reference for features, never for API shape.
- Routes, JSON fields, enum values and live event names are a contract for scripts.
  Change them on purpose.
- Peers see masked share paths only; never resolve a peer request outside its share root.
- Reuse the existing helper, component or class before adding another; delete what nothing
  uses.
- For UI changes, build with `--ui`, run the daemon with `--web-dir dist` and a temporary
  data directory (`[soulseek] connect = false`, `[web] url_base = "/client"`), and try the
  change under `/client` at desktop and 360px width.
- Never test against the public Soulseek network without an authorized account configured
  outside the repository. Do not print or ask for credentials.
