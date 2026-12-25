# mizzle

Most software forges couple git hosting tightly to a specific storage model — bare repositories on a filesystem, managed by shelling out to git CLI plumbing. This works fine at small scale but creates hard limits: you can't query history in SQL, you can't shard repos across object storage, you can't run multiple writers without careful locking, and you can't swap in a faster implementation without rewriting the whole server.

**mizzle** is a Rust library for building git servers with clean boundaries between the wire protocol, authentication, and storage. Its goal is to make it possible to explore entirely new ways of hosting git — and to make comparing them easy.

## Why this might matter

Git's HTTP smart protocol is a well-defined wire format. The server's job is: advertise refs, negotiate a common ancestor, stream a packfile. Nothing in that contract requires bare repos on disk. By separating the protocol layer from the storage layer you can implement storage any way you like — SQL, object storage, a pure-Rust git library, or the traditional git CLI — and serve it all over the same protocol that every git client already speaks.

This unlocks things that are difficult or impossible with forge software today:

- **Horizontal scaling.** Storage backends backed by distributed databases or object storage can serve fetch requests from multiple nodes without shared filesystem state.
- **Rich querying.** Storing the object graph in a relational database means you can query commit history, file ownership, and ref state with SQL — the same data that powers code review, blame, and search features — without separate indexing pipelines.
- **Correctness and performance testing.** The same integration test suite runs against every backend. You can verify that a novel backend is protocol-correct, and measure whether it's faster or slower than the baseline.
- **Novel hosting models.** Serverless git, WASM-hosted git, git over a custom transport — all are possible when storage and protocol are decoupled.

## Architecture

```
┌─────────────────────────────────────────────────────┐
│                    Transport                        │
│     (HTTP smart protocol v1/v2, SSH, Git LFS)       │
└─────────────────────┬───────────────────────────────┘
                      │
┌─────────────────────▼───────────────────────────────┐
│                  Auth layer                         │
│  RepoAccess / SshAuth — implemented by the forge    │
└─────────────────────┬───────────────────────────────┘
                      │
┌─────────────────────▼───────────────────────────────┐
│        StorageBackend trait  (+ LfsStore)           │
│  refs · objects · ingest · build_pack · graph walks │
└──────────────────┬──────────────┬───────────────────┘
                   │              │
      ┌────────────▼────────┐  ┌──▼──────────────────────┐
      │   Filesystem / NFS  │  │  Database backends      │
      │  (bare git repos)   │  │  (SQLite, TiKV)         │
      └─────────────────────┘  └─────────────────────────┘
```

The `Transport` layer requires tokio and ships with an axum adapter for HTTP (default `axum` feature) and a russh-based SSH server (`ssh` feature). Mizzle is a library, so forges can serve git and their own web API from the same process — avoiding proxy overhead between the forge API and git data access. The core protocol handlers accept generic `AsyncRead`/`AsyncWrite` types, so any tokio-based framework can integrate directly without an adapter.

The `Auth` layer is a trait the forge implements: mizzle doesn't authenticate users itself, the forge resolves identity (tokens, OIDC, SSH keys, ...) and hands mizzle a `RepoAccess` value. Mizzle passes it structured information about the operation (repo id, ref names, push kind) plus a lazy `Comparison` handle for inspecting a push's commits, diffs and signatures, and gets back a decision. The authoriser never opens the repository. See [design/auth.md](design/auth.md).

The `StorageBackend` trait is what backends implement. The same test suite runs against every backend, so correctness and performance can be compared directly. Git LFS objects go through a separate `LfsStore` trait, so they can live in the same backend as the git data or a different one.

### Backends

| Backend | Cargo feature | Storage |
|---|---|---|
| `FsGitoxide` | — | Bare repos, pure Rust via [gitoxide](https://github.com/Byron/gitoxide) |
| `FsGitCli` | — | Bare repos via the `git` CLI |
| `SqlBackend` | `sql` | SQLite (via sqlx) |
| `KvBackend` | `tikv` | [TiKV](https://tikv.org/) transactional KV (proof of concept) |
| `FsLfs` (LFS) | — | Standard git-lfs on-disk layout |

See [design/architecture.md](design/architecture.md) for the full picture and [design/roadmap.md](design/roadmap.md) for status.

### Filesystem backends

The filesystem backend has two implementations, both shipping with mizzle, primarily for validation and experimentation:

| Implementation | How it works | Use case |
|---|---|---|
| `FsGitCli` | mizzle handles auth and protocol; git CLI handles pack building, indexing, graph walks and ref updates | Ground-truth correctness and performance baseline |
| `FsGitoxide` | Pure Rust via [gitoxide](https://github.com/Byron/gitoxide) for the full stack | Performance comparison, no git CLI dependency |

For most users these are interchangeable — both serve bare repos on a local or networked filesystem. Having both makes it easy to catch divergence and to benchmark pack indexing and ref update performance between the two.

Note: on push, the received pack goes into a backend-defined *quarantine* before `authorize_push` runs, so the backend can classify each ref (fast-forward vs. force-push) and auth can walk the new commits, while fetches never see it. If auth accepts, the quarantine is promoted together with the ref updates in one compare-and-swap step; if it rejects, the quarantine is discarded and no refs move. `ProtocolLimits::max_pack_bytes` caps the size of a push. Pack metadata extraction for auth (commit/tag parsing) is shared gitoxide code, but each backend does its own classification — `FsGitCli` uses `git merge-base`.

## Notes on the git protocol spec

Some underdocumented protocol behaviours discovered during implementation:

The capability advertisement response begins:

    S: 200 OK
    S: <headers>
    S:
    S: 000eversion 2\n
    S: <capability-advertisement>

The spec then says `<capability-advertisement>` contains `000eversion 2\n` — this is misleading; the version line is part of the preamble, not repeated inside the advertisement body.

Not all fetch arguments document that multiple entries of the same argument type can be specified in a single request.
