# TelePorter

A Telegram bot that bridges conversations with other IM networks (QQ, WeChat, etc.)
through the [OneBot v11](https://onebot.dev/) protocol. Messages, media, replies, and
recalls are mirrored between a Telegram chat and a linked remote chat.

## How it works

TelePorter runs as a single binary that:

- signs in to Telegram as a bot via the [grammers](https://codeberg.org/Lonami/grammers)
  MTProto client, and
- exposes an HTTP server with a OneBot **reverse-WebSocket** endpoint at `/onebot/ws`
  that a OneBot implementation (NapCat / LLOneBot / Lagrange / go-cqhttp) connects to.

Remote events arriving over the OneBot link are bridged into Telegram, and admin commands
in Telegram drive linking and routing. See [docs/architecture.md](docs/architecture.md) and
[docs/actor-runtime.md](docs/actor-runtime.md) for the design.

## Requirements

- **Rust** (edition 2024; the Docker image builds on `rust:1.96-alpine3.23`).
- **`ffmpeg`** on `PATH` — used for media transcodes (e.g. QQ voice notes → Telegram
  ogg/opus, GIF → webm, video stickers → GIF). If it is missing, those conversions are skipped
  with a recorded diagnostic rather than failing the message.
- **`rlottie`** (system library) — renders Telegram animated stickers (`.tgs`, gzipped Lottie)
  to GIF; ffmpeg cannot decode Lottie. Install `librlottie-dev` (Debian/Ubuntu) or `rlottie-dev`
  (Alpine) to build, and the runtime `rlottie` package to run. The Docker image bundles it.
- **A Telegram bot**: `bot_token` (from [@BotFather](https://t.me/BotFather)) plus `api_id`
  and `api_hash` (from <https://my.telegram.org>), your numeric `admin_id`, and a management
  `chat_id`. For archive-topic features the management chat should be a **forum supergroup**
  with the bot as a member.
- **A running OneBot v11 implementation** (NapCat / LLOneBot / Lagrange / go-cqhttp)
  configured with a **reverse WebSocket** client pointing at TelePorter's
  `ws://<host>:<port>/onebot/ws`.

## Configuration

Copy the template and fill in real values:

```sh
cp example-config.toml config.toml
```

Key fields (see [example-config.toml](example-config.toml) and
[docs/configuration.md](docs/configuration.md) for the full schema):

- `[store] database_url` — SQLite URL, e.g. `sqlite://teleporter.db`
- `[http] bind_addr` — HTTP listen address, e.g. `127.0.0.1:8080`
- `[http.onebot] bearer_token` — token the OneBot peer sends as `Authorization: Bearer <token>`
- `[telegram.client]` — `admin_id`, `api_id`, `api_hash`, `bot_token`
- `[telegram.management] chat_id` — management chat (a forum supergroup for archive topics)
- `[telegram.media] max_download_bytes` — per-download in-memory cap (default 64 MiB; OOM guard)

> Config parsing is strict — unknown fields are rejected. All secrets live only in the TOML
> file; there are no environment-variable overrides.

## Build & run

```sh
# Build
cargo build --release

# Run — reads ./config.toml by default; pass a path to override
cargo run --release
cargo run --release -- path/to/config.toml

# Health check once it is running
curl -s http://127.0.0.1:8080/health   # -> ok
curl -s http://127.0.0.1:8080/status   # -> overload counters JSON
```

Docker (the image bundles `ffmpeg` and `rlottie`):

```sh
docker build -t teleporter .
# --restart is part of the deployment: the process retries transient network errors in-place
# with bounded backoff, but exits non-zero on permanent failures (e.g. a revoked bot token)
# and relies on the supervisor to restart it.
docker run --restart unless-stopped -v "$PWD:/data" teleporter   # entrypoint reads /data/config.toml
```

## Smoke testing a live deployment

`cargo test` covers the logic in isolation; to validate a live deployment, run end-to-end
against a **real** Telegram bot and a **running** OneBot peer. Fill in `config.toml` with real
Telegram credentials, point your OneBot peer's reverse-WebSocket client at
`ws://<host>:<port>/onebot/ws`, start the binary (`cargo run --release`), confirm `/health`
returns `ok` (and `/status` returns the overload-counters JSON) and the OneBot handshake
connects, then exercise `/link`, text/media round-trips,
replies, recalls, concurrency, and graceful shutdown.

## Documentation

| Doc | Purpose |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Overall architecture & design |
| [docs/actor-runtime.md](docs/actor-runtime.md) | Actor runtime: concurrency, lanes, backpressure, shutdown |
| [docs/onebot-protocol-core.md](docs/onebot-protocol-core.md) | OneBot v11 protocol core (connection, demux, budgets) |
| [docs/configuration.md](docs/configuration.md) | Configuration file reference |
| [docs/data-model.md](docs/data-model.md) | Database tables & schema |
| [docs/domain-model.md](docs/domain-model.md) | Domain model |
| [docs/message-abstraction.md](docs/message-abstraction.md) | `BridgeMessage` abstraction |
| [docs/rendering-rules.md](docs/rendering-rules.md) | Message rendering rules |
| [docs/telegram-adapter-boundary.md](docs/telegram-adapter-boundary.md) | Telegram adapter boundary |
| [docs/design-decisions.md](docs/design-decisions.md) | Key technology decisions & rationale |

## License

See [LICENSE](LICENSE).
