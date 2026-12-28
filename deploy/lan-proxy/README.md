# LAN HTTPS Proxy (`lan-proxy`)

Shared local HTTPS reverse proxy for stateless HomeStack HTTP services on the LAN
(for example WebXR/VR apps requiring a secure context without adding Caddy or
DNS-01 credentials to application containers).

## Runtime contract

- **Base image:** pinned `docker.io/library/caddy` (`2-alpine` digest) plus the
  static musl `homestack-lan-proxy` supervisor binary.
- **Ports:**
  - `80/tcp`: `/health/live`, `/health/ready`, `/.well-known/homestack/status`,
    and `301` redirects to HTTPS for configured route hostnames and `admin_host`.
  - `443/tcp`: TLS termination and reverse proxy for each configured route
    (`flush_interval: -1` by default for SSE, native WebSockets, forwarded
    headers), plus bearer-authenticated control routes on `HOMESTACK_ADMIN_HOST`
    only.
- **State (`/home/app`, persistent volume `64M`):**
  - `tls/`: immutable `generation-<uuid>/{cert,key}.pem` (`0600`) selected via
    an atomic `current` symlink.
  - `routes.json`: persisted route list (`0600`).
- **Control API (`https://<HOMESTACK_ADMIN_HOST>`, `Authorization: Bearer <HOMESTACK_ADMIN_KEY>`):**
  - `GET /v1/routes` — return persisted routes.
  - `PUT /v1/routes` — validate, reload Caddy (`POST /load` with
    `Cache-Control: must-revalidate`) and persist atomically.
  - `PUT /v1/secrets/tls` — validate PEM certificate/key (`{"cert": "...", "key": "..."}`),
    write a new immutable generation and reload Caddy pinned to it; rolls back
    on rejection.
- **Health and telemetry:**
  - `GET /health/live` and `GET /health/ready` (`application/health+json`) run a
    real loopback heartbeat against both the control listener and Caddy's
    `127.0.0.1:2019/config/`. `/health/ready` also fails until a TLS certificate
    is loaded.
  - `GET /.well-known/homestack/status` returns schema-3 service status.
- **Settings supplied at deployment (never committed):**
  - `HOMESTACK_ADMIN_HOST` (`proxy.homestack.app` default)
  - `HOMESTACK_ADMIN_KEY` (generated `type: key` bearer token, 32..256 chars)
  - Optional one-shot first-boot TLS bootstrap: `HOMESTACK_TLS_CERT_B64` and
    `HOMESTACK_TLS_KEY_B64` (remove from Proxmox config after first start).
- **Releases:** annotated tag `lan-proxy-X.Y.Z` via
  `python3 scripts/tag-image.py --service lan-proxy` publishes
  `ghcr.io/hipotures/homestack-lan-proxy:X.Y.Z`.
