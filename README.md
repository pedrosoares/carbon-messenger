# Carbonis

A self-hosted, Discord-inspired chat for a community that develops games.
Native desktop client (Windows and Linux) with a server that owns all data.

- **`client`** — native desktop app (egui + the `carbonis-ui` widget crate).
- **`server`** — HTTP API + WebSocket, SQLite storage, argon2 password hashing.
- **`protocol`** — types shared by the client and the server.

The server is vendor-neutral and self-hostable: it only needs a SQLite
database file. Configuration comes from environment variables.

## Layout

```
Cargo.toml        workspace manifest
protocol/         shared types (REST payloads + WebSocket events)
server/           HTTP API, WebSocket, SQLite (sqlx), migrations in server/migrations
client/           desktop UI
```

## Prerequisites

- Rust 1.95 or newer (the workspace uses edition 2024 features via dependencies).
- No system SQLite needed: `sqlx` builds the bundled SQLite engine.
- On Linux, a C toolchain and `pkg-config` for the build scripts
  (`build-essential` on Debian/Ubuntu).

### The `carbonis-ui` widget crate

The client depends on the shared UI crate by path:

```toml
carbonis-ui = { path = "/home/pedrosoares/Development/carbonis/rust_ui_crate/crates/carbonis-ui" }
```

That absolute path points at the local checkout of the widget crate. If you
build on a different machine, edit that line in `client/Cargo.toml` to point
at your own copy of `rust_ui_crate`.

## Build

```sh
cargo build            # debug, whole workspace
cargo build --release  # optimized binaries
```

Binaries land in `target/debug/` or `target/release/`:

- server: `carbonis-server`
- client: `carbonis-client`

## Run

### Server

```sh
# defaults: listens on 0.0.0.0:8080, database at ./carbonis.db
cargo run -p carbonis-server
```

Configuration (environment variables):

| Variable          | Default         | Meaning                          |
| ----------------- | --------------- | -------------------------------- |
| `CARBONIS_LISTEN` | `0.0.0.0:8080`  | Address the server binds to      |
| `CARBONIS_DB`     | `carbonis.db`   | Path to the SQLite database file |

Example:

```sh
CARBONIS_LISTEN=127.0.0.1:8080 CARBONIS_DB=/var/lib/carbonis/carbonis.db \
  cargo run -p carbonis-server
```

The database is created and migrated automatically on first start.

### Client

```sh
cargo run -p carbonis-client
```

On the sign-in screen, point **Server address** at your server (for example
`http://localhost:8080`), then register or sign in. The session (server URL +
token) is stored in the per-user config directory, so restarting the app keeps
you signed in.

## Test

```sh
cargo test             # whole workspace
cargo test -p carbonis-server   # server end-to-end tests
```

The server tests spin up the real HTTP + WebSocket server against a temporary
database and cover registration, sign-in/out, server/channel/invite creation,
joining, live message delivery, catch-up, pagination, persistence across a
restart, and the security guarantees (non-members refused, WebSocket auth,
argon2-hashed passwords, verbatim message content).

## Lint

```sh
cargo clippy --workspace --all-targets
```

## Windows notes

The client is a native Windows app (the gallery example this is based on sets
`windows_subsystem = "windows"` for release builds). It has **not** been tested
on Windows from this environment; the `carbonis-ui` path in `client/Cargo.toml`
would also need to point at a Windows-accessible checkout. The server is
platform-independent Rust and should build on Windows unchanged.

## Security model

- Passwords are hashed with **argon2id** (salted, PHC string format). Nothing
  else is stored.
- Every HTTP route authenticates through a bearer-token extractor and
  authorizes through a single `permissions::check` function, so role overrides
  can be added in one place later.
- The WebSocket is authenticated **before** the upgrade; events are only pushed
  to sockets whose owner is a member of the target server.
- Message content is stored and returned verbatim and rendered as plain text,
  so user input never executes as script or markup.