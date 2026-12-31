# syntax=docker/dockerfile:1
#
# Carbonis server image: a small multi-stage build.
#
#   docker compose build        (or: docker build -t carbonis-server .)
#
# The image contains no secrets: everything (database path, voice media
# server URL and credentials) comes from environment variables at runtime,
# see docker-compose.yml and .env.example.

# ---------- build stage ----------
FROM rust:1-slim-bookworm AS build
WORKDIR /src

# The client workspace member depends on the carbonis-ui widget crate by
# absolute path, outside this repository. This image only builds the server,
# but cargo resolves every workspace member, so drop in a stub manifest at
# that path. The stub's dependencies match Cargo.lock so --locked still works.
RUN mkdir -p /home/pedrosoares/Development/carbonis/rust_ui_crate/crates/carbonis-ui/src \
    && printf '%s\n' \
        '[package]' \
        'name = "carbonis-ui"' \
        'version = "0.1.0"' \
        'edition = "2021"' \
        '' \
        '[dependencies]' \
        'egui = "0.38"' \
        'epaint = "0.38"' \
        'js-sys = "0.3"' \
        'memmap2 = "0.9"' \
        > /home/pedrosoares/Development/carbonis/rust_ui_crate/crates/carbonis-ui/Cargo.toml \
    && touch /home/pedrosoares/Development/carbonis/rust_ui_crate/crates/carbonis-ui/src/lib.rs

# Manifests first, so the dependency build is cached across source changes.
COPY Cargo.toml Cargo.lock ./
COPY protocol/Cargo.toml protocol/
COPY server/Cargo.toml server/
COPY client/Cargo.toml client/
COPY sample-bot/Cargo.toml sample-bot/
RUN mkdir -p protocol/src server/src client/src sample-bot/src \
    && echo "" > protocol/src/lib.rs \
    && echo "fn main() {}" > server/src/main.rs \
    && echo "fn main() {}" > client/src/main.rs \
    && echo "fn main() {}" > sample-bot/src/main.rs \
    && cargo build --release --locked -p carbonis-server

# Real sources. Migrations are embedded in the binary by sqlx::migrate!,
# and the server applies them on start, so upgrading the image upgrades
# the schema without manual steps.
COPY protocol/src protocol/src
COPY server/src server/src
COPY server/migrations server/migrations
# Built-in activity pages, embedded with include_str!.
COPY server/activities server/activities
RUN touch server/src/main.rs protocol/src/lib.rs \
    && cargo build --release --locked -p carbonis-server

# ---------- runtime stage ----------
FROM debian:bookworm-slim

# ca-certificates for outbound TLS (webhooks), sqlite3 for the backup
# scripts (scripts/backup.sh uses its .backup command for a consistent
# snapshot of the live database).
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates sqlite3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /data carbonis

COPY --from=build /src/target/release/carbonis-server /usr/local/bin/carbonis-server

USER carbonis
WORKDIR /data

# All persistent state lives under /data (a volume in docker-compose.yml):
# the SQLite database and the uploaded files.
ENV CARBONIS_LISTEN=0.0.0.0:8080 \
    CARBONIS_DB=/data/carbonis.db \
    CARBONIS_STORAGE_DIR=/data/uploads

VOLUME /data
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/carbonis-server"]