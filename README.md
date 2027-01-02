# Carbon Messenger

A self-hosted, Discord-inspired chat for a community that develops games.
Native desktop client (Windows and Linux) with a server that owns all data.

- **`client`** — native desktop app (egui + the `carbonis-ui` widget crate).
- **`server`** — HTTP API + WebSocket, SQLite storage, argon2 password hashing.
- **`protocol`** — types shared by the client and the server.
- **`sample-bot`** — a small example bot built on the Developer API.

The server is vendor-neutral and self-hostable: it only needs a SQLite
database file. Configuration comes from environment variables.

The project was previously called Carbonis. The crates, binaries, installers,
Docker names and `CARBONIS_*` environment variables still use that name.

## Layout

```
Cargo.toml        workspace manifest
protocol/         shared types (REST payloads + WebSocket events)
server/           HTTP API, WebSocket, SQLite (sqlx), migrations in server/migrations
client/           desktop UI
sample-bot/       example bot (echo bot) using the Developer API
```

## Prerequisites

- Rust 1.95 or newer (the workspace uses edition 2024 features via dependencies).
- No system SQLite needed: `sqlx` builds the bundled SQLite engine.
- On Linux, a C toolchain and `pkg-config` for the build scripts
  (`build-essential` on Debian/Ubuntu), plus the ALSA development headers for
  the client's microphone capture (`libasound2-dev` on Debian/Ubuntu,
  `alsa-lib-devel` on Fedora).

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

### Windows installer

`scripts/build-windows-installer.ps1` is the repeatable command that produces
a Windows installer (MSI) for the desktop client from a clean checkout:

```powershell
./scripts/build-windows-installer.ps1
```

Run it on Windows with:

- Rust and the MSVC toolchain (rustup plus the Visual Studio Build Tools
  "Desktop development with C++" workload),
- .NET SDK 8 or newer — the script installs the WiX v6 toolset and its UI
  extension (wizard dialogs) with it when they are missing. WiX v7 is
  avoided because it requires accepting the Open Source Maintenance Fee
  EULA before it will run.

The script builds the release client with a statically linked C runtime (so
the installed app starts on machines without the Visual C++ redistributable),
then compiles `packaging/windows/carbonis.wxs` into
`target/installer/Carbonis-<version>-<arch>.msi`.

The installer is per-user (no administrator rights needed), creates a
**Carbonis** Start menu entry and is removed from Settings → Apps; uninstalling
removes the app and its Start menu entry. The server address is not baked into
the package: the app asks for it on the sign-in screen and remembers it per
user, so each install can point at any server.

The installer is **not code signed** (no certificate has been provided), so
Windows SmartScreen may warn on first run. Sign the MSI with `signtool` once a
certificate is available.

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
| `CARBONIS_STORAGE_DIR` | `uploads` | Directory for uploaded files |
| `CARBONIS_MAX_UPLOAD_BYTES` | `10485760` | Upload size limit |
| `CARBONIS_MAX_AVATAR_BYTES` | `2097152` | Size limit for profile pictures and server icons (PNG, JPEG or WebP) |
| `CARBONIS_VOICE_URL` | `ws://localhost:7880` | URL clients use to reach the voice media server |
| `LIVEKIT_API_KEY` / `LIVEKIT_API_SECRET` | `devkey` / `secret` | Voice token signing key pair |

Example:

```sh
CARBONIS_LISTEN=127.0.0.1:8080 CARBONIS_DB=/var/lib/carbonis/carbonis.db \
  cargo run -p carbonis-server
```

The database is created and migrated automatically on first start.

Voice and video also need a LiveKit media server. Without one, chat works but
joining a voice channel fails with "Connection refused". For local
development, run LiveKit in dev mode:

```sh
docker run -d --name carbonis-livekit-dev --network host \
  livekit/livekit-server:latest --dev --bind 127.0.0.1
```

Dev mode uses the key pair `devkey` / `secret`, which is also the server's
default, so no configuration is needed. Those credentials are public: use this
only on your own machine, and see
[Self-hosted deployment](#self-hosted-deployment) for a real install. After a
reboot, start it again with `docker start carbonis-livekit-dev`. Stop it before
starting the compose stack, which uses the same ports.

### Client

```sh
cargo run -p carbonis-client
```

On the sign-in screen, point **Server address** at your server (for example
`http://localhost:8080`), then register or sign in. The session (server URL +
token) is stored in the per-user config directory, so restarting the app keeps
you signed in.

### Linux package (AppImage)

A repeatable command builds an installable Linux package of the client:

```sh
scripts/package-linux.sh
```

It produces `dist/Carbonis-<arch>.AppImage` (for example
`dist/Carbonis-x86_64.AppImage`). The package carries the Carbonis name and
menu icon, and the client inside it is the same app: on the sign-in screen you
set which server it connects to with **Server address**.

Requirements: a Rust toolchain and `curl` to build it. The packaging tools
(`linuxdeploy`, `appimagetool`) are downloaded on first run and cached in
`target/package-tools`, so re-runs are fast. No FUSE is needed to build the
package; running the AppImage on a desktop uses the usual AppImage runtime.

## Self-hosted deployment

The server, its SQLite database and the uploaded files run as containers on
any Linux host with Docker and Docker Compose. Voice and video run on a
self-hosted LiveKit media server, also a container — no third-party account
is needed (NFR-4).

### Quick start

```sh
cp .env.example .env
# Generate a LiveKit key/secret pair and paste it into .env:
openssl rand -hex 8    # API key
openssl rand -hex 16   # API secret (32 characters)

docker compose up -d --build
```

This starts two services:

- **carbonis** — the HTTP API and WebSocket server, on port 8080.
- **livekit** — the self-hosted voice/video media server, on ports 7880
  (signaling), 7881 (ICE/TCP) and 50800/udp (media).

All persistent state lives in the `carbonis-data` volume: the SQLite database
(`/data/carbonis.db`) and the uploaded files (`/data/uploads`). The volume
survives restarting and upgrading the containers; the server applies pending
database migrations on start, so upgrading is just:

```sh
git pull
docker compose up -d --build
```

Point the desktop client at the host with **Server address**
`http://<host>:8080` and it can sign up, chat and join voice channels.

### Configuration

Everything is configured with environment variables; there are no secrets in
the repository or baked into the images. `.env` (gitignored) feeds the compose
file; the server itself reads the variables in the table under **Run → Server**
above. The compose file maps the defaults to the container paths
(`CARBONIS_DB=/data/carbonis.db`, `CARBONIS_STORAGE_DIR=/data/uploads`) and
passes the LiveKit pair to both services from `.env`. The compose file also
accepts `CARBONIS_PORT`, `LIVEKIT_WS_PORT`, `LIVEKIT_TCP_PORT` and
`LIVEKIT_UDP_PORT` to change the published host ports.

### Voice and video backends (NFR-4)

The server picks the voice media backend from configuration only — no code
changes and no client rebuilds are needed to switch:

- **Self-hosted LiveKit** (default, bundled in the compose stack): the client
  connects to `CARBONIS_VOICE_URL` with a token the server signs with
  `LIVEKIT_API_KEY`/`LIVEKIT_API_SECRET`. Needs no third-party account.
- **Cloudflare Realtime** (voice, webcam and screen or game streams): set
  `CARBONIS_VOICE_BACKEND=cloudflare` and the four credentials below. The
  server calls Cloudflare's Realtime SFU API and TURN API with them; clients
  get only SDP answers relayed by the server and short-lived TURN
  credentials, never the app secret or the TURN API token. Each published
  track (microphone, camera, share) and each received track is its own
  connection, with its own Cloudflare session. Members who may not connect or
  speak are refused by the same checks as on LiveKit; a camera needs the Video
  permission and a screen or game stream needs the Stream permission, checked
  on the server for every publish. A screen share or game stream carries the
  computer's audio output as a second track (captured from the system audio
  monitor of PulseAudio or PipeWire; without one the stream is video only). On
  Cloudflare that audio is its own connection, published as `screen_share_audio`
  or `game_stream_audio`. Switching back to LiveKit is
  `CARBONIS_VOICE_BACKEND=livekit` (or unset) and a restart.

  | Variable | Meaning |
  | --- | --- |
  | `CARBONIS_VOICE_BACKEND` | `livekit` (default) or `cloudflare` |
  | `CLOUDFLARE_REALTIME_APP_ID` | Realtime app id |
  | `CLOUDFLARE_REALTIME_APP_SECRET` | Realtime app secret (server only) |
  | `CLOUDFLARE_TURN_KEY_ID` | Realtime TURN key id |
  | `CLOUDFLARE_TURN_KEY_API_TOKEN` | TURN key API token (server only) |
  | `CLOUDFLARE_REALTIME_API_URL` | optional; default `https://rtc.live.cloudflare.com` |

  The server stops at startup and names any missing variable. A member who
  joins with refused credentials gets a 503 that names the variables to check.

### TLS

The server speaks plain HTTP; terminate TLS in a reverse proxy in front of it
(Caddy, nginx, Traefik, ...). Two things to keep in sync:

1. Proxy `http://<host>:8080` (or the `CARBONIS_PORT` you publish) and serve
   it as `https://chat.example.com`. Clients then use `https://chat.example.com`
   as the server address.
2. Serve the LiveKit signaling port (7880) through the same proxy as
   `wss://voice.example.com`, and set `CARBONIS_VOICE_URL=wss://voice.example.com`
   so clients get the secure URL in their voice tokens. WebSocket upgrade
   headers must be forwarded (both Caddy and nginx do this for a plain
   reverse-proxy entry).

For a LAN-only install without TLS, leave the defaults and use
`http://<host>:8080` / `ws://<host>:7880`.

### Backup and restore

`scripts/backup.sh` takes a consistent snapshot of the database (SQLite online
backup, safe while the server runs) and of the uploaded files:

```sh
./scripts/backup.sh            # writes ./backups/carbonis-<stamp>.db and uploads-<stamp>.tgz
```

Copies are also kept in the `carbonis-data` volume under `/data/backups`.

To restore (the server is stopped while the files are replaced):

```sh
./scripts/restore.sh backups/carbonis-<stamp>.db backups/uploads-<stamp>.tgz
```

Pass only the `.db` file to restore just the database. After a restore, logins,
messages and attachments from the backup are back exactly as they were.

## Developer API (bots)

Bots are external programs that act as members of your servers. A bot is an
ordinary member: it holds the permissions of its roles and nothing more, and
the server refuses every request it is not allowed to make.

### Endpoints

All endpoints require a user session token (`Authorization: Bearer <token>`),
except the ones a bot itself calls, which use the bot token the same way.

| Method | Path                                | Who                | What it does                                        |
| ------ | ----------------------------------- | ------------------ | --------------------------------------------------- |
| POST   | `/api/bots`                         | any signed-in user | Create a bot. Returns the bot **and its token once** |
| GET    | `/api/bots`                         | any signed-in user | List your bots (never includes tokens)              |
| POST   | `/api/bots/{bot_id}/reset-token`    | the bot's owner    | Replace the bot's token; the old one stops working everywhere |
| POST   | `/api/servers/{server_id}/bots/{bot_id}` | a manager of the server | Add one of your bots to the server |
| PUT    | `/api/bots/@me/commands`            | the bot             | Register the bot's slash commands                    |
| GET    | `/api/servers/{server_id}/channels/{channel_id}/commands` | whoever may post there | List the commands that can be run there |
| POST   | `/api/servers/{server_id}/channels/{channel_id}/commands` | whoever may post there | Run a command and wait for the bot's reply |
| POST   | `/api/interactions/{interaction_id}/reply` | the invoked bot | Answer a command |

Create a bot:

```sh
curl -X POST http://localhost:8080/api/bots \
  -H "Authorization: Bearer <session-token>" \
  -H "Content-Type: application/json" \
  -d '{"name": "Helper"}'
```

The response contains `id`, `username`, `owner_id`, `created_at` and `token`.
**The token is only shown here and on reset** — store it safely.

Add the bot to a server you manage (it joins with the server's default
permissions, like any new member):

```sh
curl -X POST http://localhost:8080/api/servers/<server-id>/bots/<bot-id> \
  -H "Authorization: Bearer <session-token>"
```

The bot then appears in the member list marked as a bot.

### Using the bot token

The bot token authenticates exactly like a user session:

- **HTTP**: send it as `Authorization: Bearer <bot-token>` on any API call
  (read history, post messages, ...). The server enforces the bot's roles on
  every request.
- **Live connection**: connect to `ws://<host>/api/ws?token=<bot-token>`. The
  connection is authenticated before the upgrade, and the bot only receives
  events from servers it is a member of.

### Slash commands

**Register** (with the bot token). The list replaces the bot's earlier one, so
send it on every start; an empty list removes all commands.

```sh
curl -X PUT http://localhost:8080/api/bots/@me/commands \
  -H "Authorization: Bearer <bot-token>" \
  -H "Content-Type: application/json" \
  -d '{"commands": [{"name": "roll", "description": "Roll a die",
        "options": [{"name": "sides", "description": "Number of sides",
                     "kind": "integer", "required": false}]}]}'
```

Command and option names are 1-32 of `a-z`, `0-9`, `-`, `_`; descriptions are
1-100 characters; at most 50 commands with 10 options each. `kind` is
`string`, `integer` or `boolean`.

**Using them.** Typing `/` in a channel lists the commands. Options are written
as `name:value` (`/roll sides:20`); a command with a single option also takes
the bare value (`/echo hello`). Over HTTP:

```json
{"bot_id": "<bot-id>", "name": "roll", "options": {"sides": 20}}
```

**Receiving and answering.** The bot gets this event on its live connection,
and only that bot gets it:

```json
{"type": "command_invoked", "server_id": "...", "channel_id": "...",
 "interaction_id": "...", "command": "roll", "options": {"sides": 20},
 "user_id": "...", "username": "ada"}
```

It answers once with `POST /api/interactions/{interaction_id}/reply` and
`{"content": "..."}`. The reply is posted in that channel as an ordinary
message from the bot, subject to the same checks as any other.

The bot has **10 seconds**. If it is not connected or does not answer in time,
the user's request fails with 504 and the client shows the error; a later
answer is refused with 404.

**Permissions.** Running a command needs what posting there needs: View
Channel, Post Message (Post Announcements in an announcement channel), no
timeout and the server's verification level. The bot needs the same to be
listed and to reply. Forum channels have no commands.

### Resetting the token

```sh
curl -X POST http://localhost:8080/api/bots/<bot-id>/reset-token \
  -H "Authorization: Bearer <session-token>"
```

Only the owner can reset. The new token is returned once; the old token is
refused immediately — HTTP requests get 401 and live connections are closed.

### Sample bot

`sample-bot/` contains a small echo bot. Run it with:

```sh
CARBONIS_URL=http://localhost:8080 CARBONIS_BOT_TOKEN=<bot-token> \
  cargo run -p carbonis-sample-bot
```

It connects over the WebSocket, and replies `echo: <content>` to every
message it receives in channels where its roles allow posting. It also
registers the `/echo` and `/roll` slash commands and answers them.

## Announcement channels

A channel can be of kind `text` (the default) or `announcement`. An
announcement channel is read by everyone with access to the server, but only
roles holding the **Post Announcements** permission may post into it; a direct
API post by anyone else is refused with 403.

A manager of another server may **follow** an announcement channel, so new
announcements are copied into a channel of their server, marked with the
server and channel they came from. The copy is delivered live to the target
server's members like any other message.

| Method | Path | Who | What it does |
| ------ | ---- | --- | ------------ |
| POST | `/api/servers/{id}/channels` | a member | Create a channel; `{"name": "...", "kind": "announcement"}` |
| POST | `/api/servers/{source_server}/channels/{source_channel}/follow` | a manager of the target server with access to the source | Follow: `{"server_id": "...", "channel_id": "..."}` |
| GET | `/api/servers/{source_server}/channels/{source_channel}/follows` | anyone who can read the source | List the channels it is followed into |
| DELETE | `/api/servers/{source_server}/channels/{source_channel}/follow/{target_server}/{target_channel}` | the manager who followed | Stop the copies |

Copies keep their source even if the announcement channel is later deleted:
the source is stored on the copy itself.

## Incoming webhooks and GitHub

A member with **Manage Webhooks** creates a webhook for a text or announcement
channel. The response holds its `token`, shown only once; the webhook address
is `/api/webhooks/{token}`. `secret` is optional (up to 256 characters):

```sh
curl -X POST http://localhost:8080/api/servers/<server-id>/channels/<channel-id>/webhooks \
  -H "Authorization: Bearer <session-token>" \
  -H "Content-Type: application/json" \
  -d '{"name": "GitHub", "secret": "<a long random string>"}'
```

Any service can post `{"content": "...", "username": "optional"}` to the
address. When the webhook has a secret, every post must carry
`X-Hub-Signature-256: sha256=<hex HMAC-SHA256 of the body>`, or it is refused
with 403.

To connect GitHub, add a webhook in the repository's settings with:

- **Payload URL**: `http://<your-server>/api/webhooks/<token>`
- **Content type**: `application/json` (not GitHub's default form encoding)
- **Secret**: the same `secret` as above, or empty if the webhook has none
- **Events**: pushes, pull requests and issues

Those three events post a message with the repository, who did it, the title
or commits, and a link. Other events (including GitHub's `ping`) are answered
with 204 and post nothing.

## Test

```sh
cargo test             # whole workspace
cargo test -p carbonis-server   # server end-to-end tests
```

The server tests spin up the real HTTP + WebSocket server against a temporary
database and cover registration, sign-in/out, server/channel/invite creation,
joining, live message delivery, catch-up, pagination, persistence across a
restart, and the security guarantees (non-members refused, WebSocket auth,
argon2-hashed passwords, verbatim message content). `server/tests/bots.rs`
covers the Developer API: bot creation, adding a bot to a server, the bot
receiving and replying to messages, role limits, and token reset.
`server/tests/commands.rs` covers slash commands: registering, listing,
running, the reply, the time limit and channel permissions.
`server/tests/announcements.rs` covers announcement channels: creating one,
only Post Announcements roles posting while everyone reads, following from
another server, the copy arriving with its source (live and in history), and
unfollowing.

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

To package the client as a Windows installer (MSI with Start menu entry and
uninstall), run `./scripts/build-windows-installer.ps1` — see
[Windows installer](#windows-installer) above.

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
- Bot tokens are 256-bit random secrets; a bot's password is stored as an
  argon2id hash like every other user's. Resetting a bot's token invalidates
  the old one everywhere at once, live connections included.
## Forum channels

A channel of kind `forum` holds titled posts instead of chat. Creating a post
needs **Post Message** and passes the same timeout, verification and AutoMod
checks as a message; listing and reading need **View Channel**. Messages,
webhooks and announcement follows cannot target a forum.

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/servers/{id}/channels/{channel_id}/posts` | Create a post; `{"title": "...", "content": "..."}` (title up to 100, text up to 2000 characters) |
| GET | `/api/servers/{id}/channels/{channel_id}/posts` | List posts, newest first |
| GET | `/api/servers/{id}/channels/{channel_id}/posts/{post_id}` | Read one post |

`server/tests/forum.rs` covers them.

## Moderation audit log

Every timeout, early timeout removal, ban and unban is recorded with who did
it, to whom, when and the reason if one was given. The owner and roles holding
**View Audit Log** read it under Server Settings. Moderating permissions alone
do not grant it.

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/servers/{id}/audit-log` | The newest 50 entries; `?before=<entry id>` for older ones |

The timeout request takes an optional `"reason"` (up to 512 characters). Ending
a timeout, banning and unbanning take the same as an optional JSON body,
`{"reason": "..."}`.

New moderation features add their entries with `audit::record` in
`server/src/audit.rs`, inside the transaction of the action.
`server/tests/audit.rs` covers the log.

## Renaming a server

The owner, or a member with **Manage Server**, renames a server under
**Server Settings → General**. Every member sees the new name at once. Over the
API it is `PATCH /api/servers/{id}` with `{"name": "..."}` (up to 64 bytes).

## Welcome screen

A manager of a server (the owner, or a role with **Manage Server**) writes a
welcome screen in **Server Settings**: a description (up to 500 characters) and
up to 5 suggested channels with a line each. A member who joins while it is
enabled sees it until they dismiss it or open one of its channels. Channels
they cannot view are left out.

| Method | Path | Who | What it does |
| ------ | ---- | --- | ------------ |
| GET | `/api/servers/{id}/welcome` | a member | The screen as the caller may see it; `show` says whether to display it |
| PUT | `/api/servers/{id}/welcome` | Manage Server | Replace it: `{"enabled": true, "description": "...", "channels": [{"channel_id": "...", "line": "..."}]}` |
| POST | `/api/servers/{id}/welcome/dismiss` | a member | Do not show it to the caller again |

`server/tests/welcome.rs` covers it.
