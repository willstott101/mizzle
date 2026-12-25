# DOS Protection

## What is git-specific?

Very little.  Almost all DOS protection is generic HTTP/TCP server hardening
that the forge or its infrastructure handles regardless of mizzle:

- Connection limits, rate limiting → tower middleware / load balancer
- Request body size → hyper / reverse proxy config
- TLS termination → reverse proxy or rustls
- Idle connection reaping → tokio timeouts / russh config

Only two things are git-specific enough to live in mizzle:

1. **Pack size limiting** — mizzle knows it's receiving a packfile and
   can reject it with a meaningful per-ref error ("pack exceeds the
   maximum size of N bytes") rather than a generic "request entity too
   large".  For SSH there is no framework layer, so mizzle has to enforce
   this directly.  `ProtocolLimits::max_pack_bytes` caps the pack stream
   on both transports: the push is refused as soon as the stream passes
   the limit, before auth runs, and whatever the backend had written to
   its quarantine is discarded.  It defaults to `None` (no limit); over
   HTTP the forge's body limit also applies (the example uses axum's
   `DefaultBodyLimit`), but over SSH nothing else bounds a push, so SSH
   deployments should set it.

   Over HTTP, a rejected push's remaining body is read and thrown away (up
   to 64 MiB, `drain_rejected_body` in `receive.rs`) before replying.
   Replying mid-upload closes the connection, and the client can lose the
   rejection reason.  A client with more than that left to send may see a
   generic "RPC failed" instead.

2. **Fetch negotiation limits** — only mizzle understands the negotiation
   loop.  A generic request timeout would eventually catch a runaway
   negotiation, but coarsely.  A future `max_negotiation_rounds` setting
   would cap this precisely (not yet implemented).

What mizzle does enforce today is `ProtocolLimits`
([`mizzle-proto/src/limits.rs`](../mizzle-proto/src/limits.rs)): caps on
the number of ref updates, wants, haves, want-refs and ref-prefixes in a
single request, so pathological input can't cause unbounded allocation,
plus the `max_pack_bytes` push cap above.
On the push side, `Comparison` walks are capped by
`ComparisonOptions::max_reachable_commits`.

Everything else belongs in the forge's middleware or example code.

## SSH exec timeout

The SSH server accepts all public keys at the SSH layer and defers real auth
to `SshAuth::authorize` at exec-request time.  This means unauthenticated
clients can hold open SSH sessions.  An exec timeout (`EXEC_TIMEOUT`,
10s, currently a constant in `servers/ssh.rs` and not configurable)
actively disconnects clients that open a channel but never send a git
command.  This is enforced by a spawned task, not a passive check.

## Responsibility matrix

| Threat                         | Mitigation                          | Owner                     |
|--------------------------------|-------------------------------------|---------------------------|
| Connection floods              | Connection limits, SYN cookies      | **Forge / infrastructure** |
| Idle SSH sessions              | `EXEC_TIMEOUT`                      | **Mizzle**                |
| Oversized request arguments    | `ProtocolLimits`                    | **Mizzle**                |
| Oversized push pack (HTTP)     | Body size limit; `max_pack_bytes`   | **Forge** and **Mizzle**  |
| Oversized push pack (SSH)      | `max_pack_bytes`                    | **Mizzle** (off by default — set it) |
| Infinite fetch negotiation     | `max_negotiation_rounds` (future)   | **Mizzle**                |
| Large clone bandwidth          | Rate-limit at network edge          | **Forge / infrastructure** |
| Rate limiting                  | Tower middleware / load balancer     | **Forge / infrastructure** |
| IP blocking / allowlisting     | Network policy                      | **Forge / infrastructure** |
| Abuse detection                | Domain logic in `RepoAccess`        | **Forge**                 |

## HTTP request timeouts

Two distinct problems share the word "timeout" but need separate mitigations:

**Idle TCP connections** — a client that opens a connection but never sends
HTTP request headers.  `tower_http::TimeoutLayer` does *not* cover this; it
only starts once the framework begins processing a request.  True idle-connection
protection requires configuring hyper's `http1_header_read_timeout` on the
server builder, or relying on OS-level TCP keepalives.

**Request-processing time** — how long the full request/response cycle is
allowed to take.  `TimeoutLayer` handles this, but one ceiling does not fit
all operations:

- **Git smart-HTTP (GET, POST)**: bounded by negotiation and pack-build time.
  A few minutes (e.g. 300 s) is a safe ceiling.
- **LFS batch (POST)**: pure JSON metadata exchange; should complete in seconds.
- **LFS upload (PUT)**: bounded by the client's upload bandwidth and object
  size.  Any fixed deadline kills large uploads mid-stream.  Apply no
  `TimeoutLayer` to PUT routes; rely on pack-size limits and connection-level
  flow control instead.

The example applies `TimeoutLayer` per HTTP method using axum's
`Handler::layer()`, so git operations get the short ceiling while LFS uploads
are unrestricted.

## Example code, not library code

Mizzle's example binaries / reference servers should demonstrate sensible
defaults for the forge-owned mitigations: tower concurrency limits, body
size limits, request timeouts, etc.  This makes the "pit of success" easy
to fall into without baking policy into the library.
