# matrix-guestcall

Matrix appservice that gives link-holding guests access to Element Call voice
chats on a Tuwunel homeserver.

People without a homeserver account open a shared link, get a disposable
`@guest_<hex>:<server>` Matrix user, and join the room's active Element Call
without registering. Guests are deactivated when their link is revoked, expires,
or is swept.

## Architecture

The service is a single axum binary that serves three surfaces on one port: the
Matrix appservice API (`PUT /_matrix/app/v1/transactions/{txn_id}` for Tuwunel
pushes, plus the users/rooms query endpoints), the guest API (`POST /api/join`,
`GET /api/session`), and the static SPA built from `frontend/`. State lives in a
local SQLite file (links, guests, transaction deduplication). Room commands are
handled from pushed `m.room.message` events; guest creation uses
`m.login.application_service` and per-guest deactivation follows the E1 path
(random password stored per guest, deactivated with the guest's own token and
password UIAA). The SPA embeds `@element-hq/element-call-component` and reuses
an opaque `gc_session` cookie across repeat visits.

## Quick start

### Container image

CI publishes images to GHCR:

```sh
docker pull ghcr.io/lghdnov/matrix-guestcall:latest
```

Build locally:

```sh
docker build -t guestcall:local .
docker run --rm -p 8080:8080 \
  -v guestcall-data:/data \
  -e GUESTCALL_DB_PATH=/data/guestcall.db \
  -e GUESTCALL_PUBLIC_URL=https://guest.example.com \
  -e GUESTCALL_HOMESERVER_URL=https://matrix.example.com \
  -e GUESTCALL_SERVER_NAME=example.com \
  -e GUESTCALL_AS_TOKEN=change-me \
  -e GUESTCALL_HS_TOKEN=change-me-too \
  guestcall:local
```

The image runs as non-root user `guestcall` (uid `10001`), bakes
`GUESTCALL_STATIC_DIR=/app/frontend/dist`, and pre-creates `/data` for the
SQLite volume. The homeserver URL must be reachable from inside the container
(for example `http://host.docker.internal:6168` on Docker Desktop or a shared
Docker network in production).

The image has no `HEALTHCHECK`: the service does not expose a health endpoint
yet. Probe the process, TCP port `8080`, or the SPA at `/` instead.

### Local development

```sh
cd frontend
corepack enable
pnpm install --frozen-lockfile
pnpm build
cd ..

export GUESTCALL_PUBLIC_URL=https://guest.example.com
export GUESTCALL_HOMESERVER_URL=http://localhost:6168
export GUESTCALL_SERVER_NAME=example.com
export GUESTCALL_AS_TOKEN=...
export GUESTCALL_HS_TOKEN=...
cargo run --release
```

The binary serves the SPA from `GUESTCALL_STATIC_DIR` (default
`./frontend/dist`). Open `<GUESTCALL_PUBLIC_URL>/g/<token>` to join.

Tests:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cd frontend && pnpm vitest run && pnpm tsc --noEmit && pnpm build
```

## Configuration

All configuration is read from `GUESTCALL_*` environment variables at startup.
Invalid or missing required values fail fast with a non-zero exit code. Empty
values are rejected for every variable. `GUESTCALL_AS_TOKEN` and
`GUESTCALL_HS_TOKEN` are secrets: supply them from sops-encrypted environment
files in production and never commit them.

| Variable | Type | Required | Default | Description |
| --- | --- | --- | --- | --- |
| `GUESTCALL_BIND` | socket address | no | `0.0.0.0:8080` | Address and port the HTTP server listens on. |
| `GUESTCALL_PUBLIC_URL` | `http`/`https` URL | **yes** | — | External base URL used to build guest links (`<url>/g/<token>`). |
| `GUESTCALL_HOMESERVER_URL` | string (URL) | **yes** | — | Base URL of the Tuwunel homeserver used by the appservice's server-side adapter for Client-Server API calls; may be an internal container address such as `http://tuwunel:6167` (including in production). |
| `GUESTCALL_PUBLIC_HOMESERVER_URL` | `http`/`https` URL | no | value of `GUESTCALL_HOMESERVER_URL` | Homeserver base URL returned to guest browsers (`JoinOutcome.homeserver`, passed to the SPA as `baseUrl`). Must be reachable from the public internet; defaults to `GUESTCALL_HOMESERVER_URL` when unset (local development). |
| `GUESTCALL_SERVER_NAME` | string | **yes** | — | Matrix server name; the bot is `@guestcall:<server_name>`. |
| `GUESTCALL_AS_TOKEN` | string (secret) | **yes** | — | Appservice token, authenticates appservice → homeserver requests. |
| `GUESTCALL_HS_TOKEN` | string (secret) | **yes** | — | Homeserver token, authenticates incoming appservice transactions. |
| `GUESTCALL_LINK_TTL` | duration | no | `8h` | Lifetime of a guest link. Must be greater than zero. |
| `GUESTCALL_MAX_GUESTS` | integer ≥ 1 | no | `10` | Maximum guests per link. |
| `GUESTCALL_CREATE_MIN_POWER_LEVEL` | signed integer | no | `0` | Minimum room power level required to issue `!guestcall create`. |
| `GUESTCALL_DB_PATH` | path | no | `./guestcall.db` | SQLite database file. Its parent directory must exist and be writable. |
| `GUESTCALL_STATIC_DIR` | path | no | `./frontend/dist` | Directory containing the built SPA (`index.html` plus assets). Baked as `/app/frontend/dist` in the container image. |
| `GUESTCALL_JOIN_RATE_LIMIT` | integer ≥ 1 | no | `10` | Requests per rolling 60-second window per client IP, shared by `/api/join` and `/api/session`. |
| `GUESTCALL_SWEEP_INTERVAL` | duration | no | `60s` | Interval between sweeps that deactivate expired links and their guests. Must be greater than zero. |
| `GUESTCALL_BOT_SYNC` | bool | no | `true` | Whether to start the E2EE bot sync loop. |

Durations use humantime syntax (`30s`, `15m`, `8h`, `1d`). `RUST_LOG` is also
honored through `tracing_subscriber::EnvFilter` (default `info`); release builds
emit JSON logs, debug builds emit human-readable logs.

## Bot usage

1. Invite the bot user `@guestcall:<server>` to the room. The bot must be a
   room member for room events to reach the appservice. The bot auto-accepts
   room invites from non-guest users. Invites sent before this behavior was
   deployed stay pending: kick the invited bot from the room, then invite it
   again.
2. Make sure the bot has enough power level. The bot checks its rights before
   creating a link and refuses with a room reply when it cannot invite, or when
   it cannot raise guests to the room's required call-member power level. In
   rooms where `state_default` is `50` (including default Element Call rooms
   with no per-event overrides), room admins must promote the bot to power
   level `50` or higher: the bot needs that level to edit
   `m.room.power_levels` and grant guests the call-member level they need.
   Rooms with per-event overrides for `m.call.member` /
   `org.matrix.msc3401.call.member` may need less; `!guestcall create` fails
   fast with a clear message when the bot cannot elevate guests.
3. In the room, send one of the commands (case-sensitive, extra whitespace and
   arguments allowed):
   - `!guestcall create` — the bot replies with
     `Guest link: <GUESTCALL_PUBLIC_URL>/g/<token>`. The sender must meet
     `GUESTCALL_CREATE_MIN_POWER_LEVEL`, and the bot must be able to invite
     and elevate guests to the room's required call-member power level.
   - `!guestcall revoke` — revokes the room's active link immediately and
     deactivates every guest created through it (full kill-switch). A guest
     link stays usable only while a call is active in the room: the joined
     guest is admitted only when `org.matrix.msc3401.call.member` state
     contains at least one non-expired membership. A link also expires after
     `GUESTCALL_LINK_TTL`, and its guests are deactivated by the sweep worker.

Guests are disposable `@guest_<16 hex>:<server>` users created per
(link, browser session). Returning from the same browser reuses the same guest
while the link stays valid.

## Appservice registration

Tuwunel loads Synapse-style appservice registration YAML from a directory.
Set the directory in `tuwunel.toml`:

```toml
[global]
appservice_dir = "/etc/tuwunel/appservices"
```

or with the equivalent environment override `TUWUNEL_APPSERVICE_DIR` on the
Tuwunel container, and place a registration file (for example
`/etc/tuwunel/appservices/guestcall.yaml`) inside it. Tuwunel reads the
directory at startup and materializes the bot user defined by
`sender_localpart`.

Registration shape:

```yaml
id: guestcall
url: http://guestcall:8080
as_token: <random secret, 64 hex chars>
hs_token: <different random secret, 64 hex chars>
sender_localpart: guestcall
rate_limited: false
namespaces:
  users:
    - exclusive: true
      regex: '^@guest_[0-9a-f]+:<server_name>$'
```

- `url` is the base URL Tuwunel uses to push transactions; it must be reachable
  from the homeserver (for example `http://guestcall:8080` on a shared Docker
  network, or the public HTTPS URL).
- `as_token` and `hs_token` must be two distinct random secrets. In the target
  infrastructure they live in the sops-encrypted env/secret files and the
  registration file is itself sops-encrypted; never commit real tokens.
- The production namespace regex is anchored to the server name
  (for example `^@guest_[0-9a-f]+:aaal\.ooo$`). Tuwunel applies the regex
  unanchored, so anchoring hardens the exclusive namespace to this server's
  guests only.
- The same `as_token` and `hs_token` values must be given to the service via
  `GUESTCALL_AS_TOKEN` and `GUESTCALL_HS_TOKEN`.

## Operational notes

- **Deactivation (E1):** Tuwunel v1.9.0 cannot deactivate a virtual user with
  `as_token` alone. The service registers each guest with a random password,
  stores it in SQLite, and deactivates the guest with the guest's own access
  token plus `m.login.password` UIAA. Password-at-registration also avoids
  Tuwunel's `is_guest: true` misclassification of password-less appservice
  users. Verify that deactivating a guest drops them from the room: the spike
  observed a `m.room.member` `leave` event after deactivation, but the causal
  link was log-only and should be confirmed by a live smoke test.
- **Bot power level:** the bot must be able to invite guests and to raise them
  to the room's required call-member power level. In rooms where `state_default`
  is `50` and there are no per-event overrides, the bot needs power level `≥ 50`
  to update `m.room.power_levels`; `!guestcall create` fails fast with a room
  reply asking an admin to promote it otherwise. Rooms with per-event
  `m.call.member` / `org.matrix.msc3401.call.member` overrides may allow a lower
  guest level, while a bot at power level `0` still cannot invite or elevate.
  Guests are raised to the required call-member level after joining so they can
  publish call membership state.
- **Reverse proxy:** run the service behind Caddy (or another trusted proxy)
  on a private network, not directly exposed. The join rate limiter derives the
  client IP from the rightmost untrusted `X-Forwarded-For` entry.
- **State:** SQLite stores links, guests (including their per-guest passwords
  and access tokens), and transaction IDs. The bot SDK store (`bot-sdk/` next
  to the DB, derived from `GUESTCALL_DB_PATH`) holds the bot's Olm private keys
  at rest on the same volume as the guest credentials, so it shares the same
  threat model: persist the data on a volume and protect it accordingly (for
  example `GUESTCALL_DB_PATH=/data/guestcall.db` with a named volume mounted at
  `/data`). Passphrase-encrypting the SDK store is a possible follow-up.

## CI and container publishing

`.github/workflows/ci.yml` runs on pushes to `main` and `feat/**`, tags `v*`,
pull requests to `main`, and manual dispatches:

- `rust`: Rust `1.88` with `cargo fmt --check`, `cargo clippy --all-targets --
  -D warnings`, `cargo test`, and `cargo check --release` on Ubuntu.
- `frontend`: Node 22, pnpm via corepack, `pnpm install --frozen-lockfile`,
  `pnpm vitest run`, `pnpm tsc --noEmit`, and `pnpm build`.
- `image`: builds the multi-stage `Dockerfile` after `rust` and `frontend` pass
  and publishes to `ghcr.io/lghdnov/matrix-guestcall` using `GITHUB_TOKEN`:
  - push to `main`: `latest` and `sha-<short>`;
  - push of a `v*` tag: semver tags (`<version>`, `<major>.<minor>`) and
    `sha-<short>`;
  - `workflow_dispatch`: `dispatch-<run_number>` and `sha-<short>`;
  - pull requests and feature-branch pushes: build only, no push.
