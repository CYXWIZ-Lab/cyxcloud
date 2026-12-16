# The front door (`cyxwiz-front`)

One address for the whole CyxWiz server side (TOFIX168). Every client — the
Engine, the `cyxcloud` CLI, storage and server nodes, the website — talks to
the front door; the front door talks to the services on a private network.

```
client ──TLS──▶ cyxwiz-front :8000/443 ──▶ central   :50051 (gRPC cyxwiz.*)
                 sign-in check            ├▶ gateway  :50060 (gRPC cyxcloud.*)
                 limits, audit            ├▶ gateway  :8180  (/api/datasets/, /api/v1/auth/)
                                          └▶ API      :3002  (/api/*)
```

## Run it

```
JWT_SECRET=... ADMIN_JWT_SECRET=... cyxwiz-front [--config front.toml]
```

Locally: `deploy/local/run-service.ps1 front` (cyxwiz_web), part of
`start-local.ps1`. Without a config file it listens on `[::]:8000`, every
IPv4 and IPv6 address (so `http://localhost:8000` works where localhost is
`::1` first, as on Windows), plain HTTP, and routes to the services on this
machine. A client on IPv4 is logged, limited and forwarded as its plain
address (`127.0.0.1`, not `::ffff:127.0.0.1`).

Clients then use one address:

```
cyxcloud login --server http://HOST:8000      # front door without TLS (LAN)
cyxcloud login --server https://cloud.cyxwiz.ai   # with TLS
```

## What it does to every request

| Step | Rule |
| --- | --- |
| Limit | at most `requests_per_minute` (default 1200) per client address; the address is the connection's, or `CF-Connecting-IP` when the connection comes from a `trusted_proxies` address (a Cloudflare tunnel). Over the limit: HTTP 429 / gRPC RESOURCE_EXHAUSTED. |
| Route | gRPC by package, HTTP by path prefix; the longest prefix wins. Nothing else is served (HTTP 404 / gRPC UNIMPLEMENTED). |
| Sign-in | a request with `Authorization: Bearer` must carry a valid, unexpired token signed with `JWT_SECRET` or `ADMIN_JWT_SECRET`; otherwise HTTP 401 / gRPC UNAUTHENTICATED, and the service never sees it. A request without a token goes through and the service decides (sign-in, node registration and dataset streams need none). The services check tokens again. |
| Size | an HTTP body above `http_body_bytes` (default 16 MB) is refused (413) or cut. gRPC streams (dataset uploads) are left to the services. |
| Forward | gRPC over HTTP/2, HTTP over HTTP/1.1; streams and trailers pass through; `X-Forwarded-For` gets the client address appended (the gateway, with `TRUSTED_PROXY_HOPS=1`, takes that last entry for its own limits), `-Proto` and `-Host` are added, connection headers dropped. A service that does not answer: 502 / gRPC UNAVAILABLE. |
| Audit | one log line per request (target `audit`): client address, `tls` (which listener), method, path, route, status, account (the token's `sub`), milliseconds. Never a token. |

`/s3/` reaches the gateway's S3 API (the website's Drive), with its own body
cap of 256 MB, the gateway's own. The gateway takes only a signed-in user's
token there and serves only that user's bucket, `user-<their id>`.

Not routed on purpose: every service's `/metrics` and `/health`, the
gateway's `/ws`, and central's REST (admin, internal).

`GET /health` is the door's own: `{"front":"ok","services":{"central":"up",
"gateway":"up","api":"up"}}`, 503 when a service does not accept a
connection. `cyxcloud doctor` reads it through the door.

## TLS and the internal listener

With `tls_cert` / `tls_key` the `listen` port speaks TLS only (HTTP/2 and
HTTP/1.1 by ALPN): a plain request there is not answered. The services on the
server's private network (the compose healthcheck, the website calling the
door as `http://front:8000`) use `internal_listen`, a second, plain listener
with the same routes, sign-in check, limits and audit. Publish only `listen`;
`X-Forwarded-Proto` tells the services which listener a request came
through. Certificates, the CyxWiz test CA and the production steps:
[tls.md](tls.md).

## front.toml

```toml
listen = "[::]:443"                            # IPv4 and IPv6; "0.0.0.0:443" for IPv4 only
tls_cert = "/etc/cyxwiz/front/fullchain.pem"   # both or neither
tls_key  = "/etc/cyxwiz/front/privkey.pem"
internal_listen = "0.0.0.0:8000"               # with TLS only: plain, for the server's own
                                               # services (healthcheck, website); never publish it
trusted_proxies = ["127.0.0.1"]                # e.g. cloudflared on this box
client_ip_header = "cf-connecting-ip"

[limits]
requests_per_minute = 1200
http_body_bytes = 16777216

# Without [[route]] entries: the local defaults below.
[[route]]
name = "central"
prefix = "/cyxwiz."
upstream = "http://central:50051"
grpc = true

[[route]]
name = "gateway"
prefix = "/cyxcloud."
upstream = "http://gateway:50060"
grpc = true

[[route]]
name = "gateway"
prefix = "/api/datasets/"
upstream = "http://gateway:8180"

[[route]]
name = "gateway"
prefix = "/api/v1/auth/"
upstream = "http://gateway:8180"

[[route]]
name = "gateway"
prefix = "/s3/"
upstream = "http://gateway:8180"
body_bytes = 268435456        # this route's cap in place of http_body_bytes

[[route]]
name = "api"
prefix = "/api/"
upstream = "http://api:3002"
```

A service that does not always run, such as a training group's coordinator,
gets `optional = true`. While it is off, `/health` names it `"off"` and still
answers 200, and a call to it gets `UNAVAILABLE`:

```toml
[[route]]
name = "coordinator"
prefix = "/cyxwiz.protocol.TrainingGroupService/"   # longer than "/cyxwiz.", so it wins
upstream = "http://coordinator:50061"
grpc = true
optional = true
```

`body_bytes` is for HTTP routes only: the services cap gRPC streams, so a gRPC
route with it is refused. Unknown keys are refused too, so a typo does not
silently change the door.

## Not there yet

- Limits shared across several doors (Redis), per-account quotas (TOFIX176 P6).
