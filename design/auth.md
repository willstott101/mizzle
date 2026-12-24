# Auth

How mizzle hands authorisation decisions back to the embedding forge,
and how commit-signature and push-certificate verification fit into
that.

For the wider architecture see [architecture.md](architecture.md).

## Implementation status

This document describes the target design.  What exists in the code
today (see [auth-implementation-plan.md](auth-implementation-plan.md)
for the phases):

| Feature | Status |
|---|---|
| `PushContext`, `authorize_preliminary` / `authorize_push`, `Comparison` handle (Phase A) | Implemented |
| `verification_keys` / `verify_external` plumbing, lazy signed-payload reconstruction (Phase B) | Implemented |
| Native OpenPGP / SSH / X.509 verifiers (Phase C) | **Not yet** — `verify` returns `UnknownKey` when no keys are supplied, otherwise `UnsupportedFormat`, unless `verify_external` overrides |
| Push certificates — `push_cert()`, `verify_push_cert()`, `push_cert_nonce_seed` (Phase F) | **Not yet** — specified below |
| `Comparison::receipt()` (Phase F) | **Not yet** — specified below |
| Optional `serde` feature for audit types | Implemented |

Sections and rows describing unimplemented features are marked as planned.

## Principles

Two rules govern every interface in this document:

1. **Auth never opens the repository.** Everything an authoriser needs to
   make a decision is delivered through the trait surface as plain values
   or via a `Comparison` handle whose accessors are explicit and bounded.
   The forge never has to call `git rev-list` itself or open the object
   graph behind mizzle's back.
2. **Nothing a push sends is live until auth passes.** No pack data is
   read before preliminary auth.  After it, the pack goes into a
   backend-defined quarantine that the `Comparison` handle can read but
   fetches cannot, and that no ref points at.  The quarantine is promoted
   together with the ref updates if `authorize_push` accepts, and
   discarded if it rejects (see
   [architecture.md § Push receive flow](architecture.md#push-receive-flow)
   for what each backend does).

Mizzle does not legislate *when* the forge spends its latency budget — see
[§ Strategies](#strategies) for the common shapes.

## Layers

```
┌──────────────────────────────────────────────────────────────┐
│  Transport     e.g. HTTP smart protocol · SSH                │
└──────────────────────────────┬───────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────┐
│  Identity     Resolved by the forge before mizzle is called. │
│               HTTP: forge handler / middleware.              │
│               SSH:  russh accepts all keys, defers to        │
│                     SshAuth::authorize at exec time.         │
└──────────────────────────────┬───────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────┐
│  RepoAccess   per-request, constructed by forge with         │
│               identity already resolved                      │
└──────────────────────────────┬───────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────┐
│  Mizzle pipeline                                             │
│   fetch  → list_refs · negotiate · build_pack                │
│   push   → preliminary auth · stage · ingest · inspect ·     │
│            authorize_push (lazy verification) · commit       │
└──────────────────────────────────────────────────────────────┘
```

The two transports listed in the diagram are the ones mizzle ships
integrations for; the trait surface is transport-agnostic and a forge
can wire any front-end that produces a `RepoAccess` value.

## Identity vs authorisation

Identity is established before mizzle is called. The trait surface is
deliberately silent on identity — the forge models it however it likes
(numeric user id, opaque token, verified-email set) inside its own
`RepoAccess` impl. The two integrations mizzle currently ships are:

* **HTTP** — the forge runs in front of mizzle (e.g. an axum handler
  that already authenticated the request via headers, cookies, tokens,
  or mTLS) and constructs the `RepoAccess` value passed to `serve_*`.
* **SSH** — russh accepts every public key, then defers to
  `SshAuth::authorize(user, key, repo_path)` at exec time. That single
  call resolves identity *and* loads permissions; the returned
  `RepoAccess` carries both.

Other transports (git-daemon, in-process callers, custom protocols)
follow the same pattern: resolve identity, construct `RepoAccess`, hand
it to the protocol functions.

## Strategies

Auth methods run on the push hot path; their latency lands on every
push. Mizzle imposes no shape on how the forge spends that budget. The
three common patterns:

* **Front-loaded.** Resolve every permission at `RepoAccess`
  construction (HTTP middleware, `SshAuth::authorize`). Per-call
  methods become pure value comparisons against pre-loaded data.
  Fastest steady-state; pays the cost even on rejected pushes.
  Good default for forges with cheap permission lookups (cached
  in-process, local DB).
* **Per-push resolved.** `authorize_preliminary` does the lookup
  and returns a typed `Self::PushContext` carrying the resolved
  state; the full `authorize_push` reads from `ctx`. Pays once per
  push, can short-circuit cheaply on obvious rejections, no
  interior mutability needed to share state between the two calls.
  Recommended when permission resolution is non-trivial (network
  round-trip, complex aggregation).
* **Lazy / pull-based.** The `Comparison` handle passed to
  `authorize_push` only computes a field (per-ref new commits,
  dropped commits, ref diffs, signature verification) when the
  forge actually accesses it. Useful when policy is sparse — e.g.
  only `refs/heads/main` triggers the expensive checks.

These compose. A typical forge front-loads permissions at construction,
uses `PushContext` to carry resolved branch-protection rules, and reads
from the lazy `Comparison` accessors only on the refs it cares about.

## The push pipeline

```
0. forge handler                  resolve identity, construct RepoAccess
1. read_receive_request           parse ref-update headers (planned:
                                  or the push-cert block, if the client
                                  used `git push --signed`, validating
                                  the cert nonce statelessly)
2. authorize_preliminary          refnames + PushKind only;
                                  returns PushContext
3. quarantine_pack                stream the pack (capped at
                                  max_pack_bytes) into the backend's
                                  quarantine; no ref points at it
4. inspect_quarantine             extract commit/tag metadata + signatures
5. authorize_push                 forge gets a Comparison handle (reading
                                  through the quarantine view) and the
                                  PushContext from step 2; signature
                                  verification, reachability walks, and
                                  ref-diffs are computed lazily on access
6. promote                        on Ok: objects + all ref updates in one
                                  CAS step; otherwise discard
7. post_receive                   CI triggers, audit log
```

The forge's own pipeline (TLS termination, identity resolution,
rate-limiting, request routing) runs at step 0; mizzle takes over at
step 1. Step 5's lazy computations all dispatch to the configured
storage backend.

## The `Comparison` handle

`Comparison` is the read-only view a forge sees during `authorize_push`.
It exposes lazy accessors over the staged pack and the existing repo
state:

| Accessor                       | What it gives the forge                                                                                  | Cost on first access                                              |
|--------------------------------|----------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------|
| `refs() -> &[PushRef]`         | The refs being updated (refname, kind, old_oid, new_oid).                                                | O(1).                                                             |
| `new_commits(ref)`             | Commits introduced on this ref by this push, parent-first, deduped against pre-existing refs and earlier refs in the same push. | One reachability walk; configurable cap.                          |
| `dropped_commits(ref)`         | Commits reachable from `old_oid` but not `new_oid` — what a force-push or delete would lose.             | One reachability walk; configurable cap.                          |
| `ref_diff(ref)`                | Path-level summary: added / modified / removed paths with mode and oid.                                  | Tree walk against the parent tree; cached.                        |
| `verify(commit)`               | `&VerificationStatus` for a commit signature; runs crypto on first access, batches `verification_keys`.  | One verifier dispatch; key resolution batched per push.           |
| `verify_tag(tag)`              | Same, for annotated tag signatures.                                                                      | Same.                                                             |
| `read_blob(oid, cap)`          | Blob bytes for content-inspection policies (e.g. `.gitmodules`, secret-scanning).                        | O(blob size); `None` if not in the staged pack or above the cap.  |
| `pack_metadata()`              | Object identities and sizes from pack inspection.                                                        | Already populated by step 4.                                      |
| `tags()`                       | Annotated tags introduced by this push.                                                                  | Populated by step 4.                                              |
| `push_cert()` *(planned)*      | `Option<&PushCert>` — parsed `git push --signed` certificate, if the client sent one.                    | Already parsed by step 1; `verify()` on it runs lazily, same as commit signatures. |
| `receipt()` *(planned)*        | Owned `PushReceipt` — every ref, every new commit's verification status, the push-cert's verification status. See [§ `Comparison::receipt`](#comparisonreceipt--an-audit-log-convenience). | Default method built from the accessors above; pays only for what wasn't already cached. |

A forge that touches only `refs()` pays nothing beyond what the pipeline
already did. A forge that calls `dropped_commits` for every ref pays for
the walks. The pattern is the same shape as GraphQL resolvers and
bevy_ecs queries: the *access pattern is the declaration of needs*, no
separate machinery.

The same `Comparison` shape is intended to back MR-time evaluation
(cross-branch, potentially cross-repo) so a forge can write
`fn check(c: &impl Comparison) -> Result<…>` once and reuse it for both
push-time and merge-request-time policies.

## Committer verification — supported flows

Mizzle will ship verifiers for the three commit-signature formats that
account for essentially all real-world signed commits.  *(Planned,
Phase C: the dispatch and key-resolution plumbing exist, but no native
verifier is wired in yet — until then, only `verify_external` can
produce a `Verified` status.)*

| Format                       | Forge supplies                                                                                              |
|------------------------------|-------------------------------------------------------------------------------------------------------------|
| **OpenPGP**                  | armoured public keys                                                                                        |
| **SSH**                      | SSH pubkeys, namespace `git` (per `git config gpg.ssh.allowedSignersFile`)                                  |
| **X.509 / S/MIME (static)**  | trust roots, optional CRL/OCSP policy                                                                       |

Verification is lazy. When the forge calls `comparison.verify(commit)`:

1. Mizzle detects the signature format from the header bytes.
2. If a native verifier is enabled for that format, mizzle batches
   `(email, format)` signers and calls
   `RepoAccess::verification_keys(&signers)` once per push to resolve
   candidate keys, then runs the matching verifier against the
   reconstructed signed payload.
3. `RepoAccess::verify_external` is then offered the signature; if it
   returns `Some(status)`, that result wins. If it returns `None`,
   mizzle's verdict stands (or `UnsupportedFormat` if no native
   verifier handled it).
4. The result is cached on the `Comparison` so subsequent
   `verify(commit)` calls are O(1).

The forge never sees raw signature bytes or signed payloads on the
common path — the trait surface stays narrow and the cost of shipping
kilobytes-per-commit across the auth boundary is paid in-process once,
by mizzle, against keys the forge already had cached.

### Sigstore / gitsign — the escape hatch

Sigstore-signed commits (gitsign) cannot be verified against a static
key. The signing certificate is short-lived, issued by Fulcio against an
OIDC identity, and audited via a Rekor transparency log entry whose
Signed Entry Timestamp is embedded in the signature. Verification
needs:

- Fulcio root CA + Rekor public key (static trust anchors)
- the certificate chain extracted from the CMS blob
- the SET / inclusion proof, also in the CMS blob
- a policy mapping OIDC issuer + SAN → forge identity

This is more than mizzle should bake in. Forges that want gitsign
implement `verify_external`, which receives the
`(format, raw_signature, signed_payload)` tuple and returns a
`VerificationStatus` directly.

A reference adapter crate may live alongside mizzle later; it is not
part of the core library.

### Out of scope

- **Long-lived X.509 with custom revocation infrastructure** —
  forge-implementable via `verify_external`.
- **Bespoke signature formats in non-`gpgsig` headers** — forges that
  ship custom git clients can use `verify_external`.
- **Timestamping authorities other than Rekor** — `verify_external`.
- **Read-side authorisation** (per-ref read protection, fetch deny on
  private branches). This document covers push only; v1 assumes
  "if you can reach the repo, you can fetch everything".
- **Asynchronous / queued approval** (e.g. "first push from a new
  account → human review → eventual decision"). `authorize_push` is
  synchronous; defer-to-human-review workflows belong outside mizzle,
  e.g. by accepting into a quarantine ref namespace and gating
  promotion via the forge UI.

## Push certificates — `git push --signed`

*Not yet implemented (Phase F of the
[implementation plan](auth-implementation-plan.md)).  mizzle does not
currently advertise `push-cert`, and none of the types or methods in
this section exist yet.*

Committer verification (above) tells the forge whether a *commit* was
signed by a trusted key. It says nothing about the *push itself* — the
transport-level "these refs move from these old OIDs to these new
OIDs, right now" action is never part of any commit's hashed content,
so no commit signature can attest to it. `git push --signed` closes
that gap: the client signs a certificate covering the exact ref-update
set plus a server-supplied nonce, before the pack is even generated.

### Wire shape

When the ref advertisement includes `push-cert=<nonce>`, the client
sends a `push-cert` block instead of the plain ref-update commands:

```
PKT-LINE("push-cert" NUL capability-list LF)
PKT-LINE("certificate version 0.1" LF)
PKT-LINE("pusher" SP ident LF)
PKT-LINE("pushee" SP url LF)
PKT-LINE("nonce" SP nonce LF)
*PKT-LINE("push-option" SP push-option LF)
PKT-LINE(LF)
*PKT-LINE(command LF)              ; old/new/refname, same shape as
                                    ; the unsigned command list
*PKT-LINE(signature LF)            ; PGP or SSH armoured block
PKT-LINE("push-cert-end" LF)
```

The `command` lines inside the cert *are* the ref updates for this
push — mizzle reads them from there instead of the plain command list
when a cert is present; there is exactly one ref-update source per
push, never both.

### Nonce, statelessly

Git's own implementation validates the nonce via
`receive.certNonceSeed`: the server advertises `HMAC(seed, timestamp)`
as the nonce, the client signs it back unchanged inside the
certificate, and the server recomputes the HMAC to classify the result
as `Ok` / `Slop` (clock skew, within a configurable tolerance) / `Bad`
/ `Missing`. No server-side state or storage is required — this fits
mizzle's per-request, horizontally-scalable model exactly as well as
signature verification does. The forge supplies the seed once,
mizzle derives and compares:

```rust
/// HMAC seed for push-cert nonces. `None` (the default) disables
/// push-cert support: mizzle does not advertise the `push-cert`
/// capability and the pipeline behaves exactly as it does today.
fn push_cert_nonce_seed(&self) -> Option<&[u8]> {
    None
}
```

Nonce validation happens in `read_receive_request`, ahead of pack
transfer — a `Bad` nonce is rejected at the same point and the same
cost as step 2's ref-name checks (no repository access, no crypto).
`Slop` tolerance is a `ProtocolLimits`-style config value (see
[`mizzle-proto/src/limits.rs`](../mizzle-proto/src/limits.rs) for the
existing pattern), not a forge decision — it is about clock skew
tolerance, not policy.

### `PushCert`

| Field / accessor    | What it gives the forge                                                                                    |
|----------------------|--------------------------------------------------------------------------------------------------------------|
| `pusher`             | Raw `ident` line from the certificate — name + email, self-reported by the client, exactly like commit author/committer. Not verified identity by itself. |
| `pushee`             | The URL the client believes it's pushing to — a cross-check against SSRF/URL-confusion, not an identity signal. |
| `nonce_status`       | `Ok`, `Slop { skew }`, `Bad`, `Missing` — mirrors git's own `--signed` verification states.                   |
| signature (via `Comparison::verify_push_cert`) | `&VerificationStatus`, the same type used for commits/tags. Dispatches through the same `verify_native` / `verify_external` machinery as Phase B/C (PGP and SSH only — git itself does not support X.509 push certs), because forges already have `verification_keys` wired up for pusher identity. Lazy, cached. |

Signature verification is deliberately routed through the *same*
verifier plumbing as commit/tag signatures rather than a parallel
implementation — same formats, same key-resolution callback, same
`VerificationStatus` enum, same `verify_external` escape hatch for
Sigstore-style flows.

### Why this matters more than commit signing, for "who pushed this"

A `Verified` push-cert is a materially stronger claim than a
`Verified` commit signature: it attests "the holder of this key
authorized *this exact set of ref moves, at this moment, against this
nonce*" — a transaction, not a content claim. It cannot be replayed
(nonce-bound), it cannot be forwarded from an unrelated push
(ref-update-bound), and unlike commit signatures it says nothing about
authorship, so it composes cleanly with unsigned commits, rebases, or
squash-merges. A forge that wants strong "who pushed this" evidence
without insisting every commit be signed gets it from the push-cert
alone; a forge that also insists `pusher` matches the pre-authenticated
identity on `RepoAccess` gets the closest thing git has to
non-repudiable "X pushed this, right now."

### Failure model additions

- **`nonce_status` is `Bad`** — rejected in `read_receive_request`,
  before pack transfer; same failure shape as a malformed ref-update
  line.
- **`nonce_status` is `Missing`** (client sent a cert with no nonce,
  or none at all when the forge expected one) — surfaced to
  `authorize_push` via `Comparison::push_cert()`; the forge decides
  whether an unsigned/uncertified push is acceptable, same as any
  other policy gap.
- **Cert signature fails verification** — surfaces as
  `VerificationStatus::BadSignature` from `verify_push_cert`, same
  handling as a tampered commit signature.
- **No cert sent at all** — `push_cert()` returns `None`. Mizzle never
  requires a push-cert; forges that want to enforce one check for
  `None` themselves in `authorize_push`.

## `Comparison::receipt` — an audit-log convenience

*Not yet implemented (Phase F).  Forges can build the same summary today
by looping over `refs()`, `new_commits()` and `verify()` in
`post_receive`.*

Neither commit-signature nor push-certificate verification runs unless
something asks for it — that's the point of making them lazy
accessors. But that laziness is also a footgun for the one use case
those two features exist to serve: `post_receive` is the natural place
to write "who pushed what, verified how" to an audit log, and it's
easy to write a `post_receive` that records the pusher and refs but
never actually calls `verify()` or `push_cert()` — quietly dropping
the verification data that would have made the record trustworthy.

`Comparison::receipt()` closes that gap without adding a new cost
path — it's a default method defined entirely in terms of the other
accessors:

```rust
pub struct PushRefOutcome {
    pub refname: String,
    pub kind: PushKind,
    pub old_oid: ObjectId,
    pub new_oid: ObjectId,
}

pub struct PushCertSummary {
    pub pusher: String,
    pub pushee: String,
    pub nonce_status: NonceStatus,
}

pub struct PushReceipt {
    pub refs: Vec<PushRefOutcome>,
    pub commit_verifications: Vec<(ObjectId, VerificationStatus)>,
    pub push_cert: Option<(PushCertSummary, VerificationStatus)>,
}

pub trait Comparison<'a> {
    // ...existing required methods...

    /// Walks every ref's new commits and the push-cert (if any),
    /// collecting an owned summary suitable for an audit log. Defined
    /// entirely in terms of the accessors above — override only if a
    /// different aggregation is needed.
    fn receipt(&self) -> Result<PushReceipt, ComparisonError> {
        let mut commit_verifications = Vec::new();
        for r in self.refs() {
            for c in self.new_commits(r)? {
                commit_verifications.push((c.oid, self.verify(c)));
            }
        }
        Ok(PushReceipt {
            refs: self.refs().iter().map(PushRefOutcome::from).collect(),
            commit_verifications,
            push_cert: self.push_cert()
                .map(|cert| (cert.summary(), self.verify_push_cert())),
        })
    }
}
```

`Comparison` has exactly one implementor — mizzle itself; forges only
ever consume `&dyn Comparison`, they never implement the trait. That
makes `receipt()` free to add as a *default* method: no forge-side
implementation burden, and a forge that never calls it pays nothing
beyond what `authorize_push` already triggered. A forge that does call
it — typically from `post_receive` — pays exactly what it would have
paid writing the same loop by hand, reusing whatever `verify()` /
`verify_push_cert()` results are already cached rather than
recomputing them. `PushReceipt` is owned (not borrowed from
`Comparison`) so it can cross into the `'static` `post_receive` future
per [`PostReceiveFut`](../mizzle/src/traits.rs)'s lifetime contract.

Deliberately not part of `RepoAccess`: it needs no forge-specific
behaviour, and putting it on `Comparison` instead keeps `RepoAccess`'s
required surface — the one every forge has to implement — unchanged.

## Trait surface

The canonical definition lives in
[`mizzle/src/traits.rs`](../mizzle/src/traits.rs). The shape below is
illustrative; the actual signatures, default impls, and bounds may
evolve. Types like `VerificationStatus`, `SignatureFormat`, and
`SignedIdentity` are marked `#[non_exhaustive]` so future variants are
not breaking.

```rust
pub trait RepoAccess {
    type RepoId;
    type PushContext: Default;

    fn repo_id(&self) -> &Self::RepoId;

    /// Cheap classification before pack data is transferred.
    /// Returns a typed value carried into authorize_push.
    fn authorize_preliminary(
        &self,
        refs: &[PushRef<'_>],
    ) -> Result<Self::PushContext, String>;

    /// Full authorisation. The forge inspects whatever it needs
    /// through the Comparison handle; everything is lazy and cached.
    fn authorize_push(
        &self,
        ctx: &Self::PushContext,
        push: &dyn Comparison<'_>,
    ) -> Result<(), String>;

    /// Resolve candidate verification keys for a batch of (email,
    /// format) signers. Default: no keys → every signed commit
    /// verifies as `UnknownKey`.
    fn verification_keys(
        &self,
        signers: &[Signer<'_>],
    ) -> HashMap<SignerKey, Vec<VerificationKey>>;

    /// Per-signature override / escape hatch. Native verifier runs
    /// first. If this returns Some, that result wins; if None, the
    /// native verdict stands.
    fn verify_external(
        &self,
        sig: &ExternalSig<'_>,
    ) -> Option<VerificationStatus>;

    /// (planned, Phase F) HMAC seed for push-cert nonces. `None` (the
    /// default) disables push-cert support entirely: mizzle does not
    /// advertise the `push-cert` capability.
    fn push_cert_nonce_seed(&self) -> Option<&[u8]> {
        None
    }

    /// Called after refs are updated. Cannot abort. The returned future
    /// is 'static: copy anything needed out of `push` before building it.
    fn post_receive(&self, push: &dyn Comparison<'_>) -> PostReceiveFut;

    fn auto_init(&self) -> bool;

    /// Gate a Git LFS batch request. See lfs-backend-plan.md.
    fn authorize_lfs(
        &self,
        op: LfsOperation,
        git_ref: Option<&str>,
    ) -> Result<(), String>;
}
```

`Signer` carries the identifying material mizzle extracted from each
signature: the email from the commit header plus the format-specific
identifier from the signature blob (PGP key id, SSH fingerprint, X.509
subject / SAN). Forges look up keys by whichever of these is meaningful
for their key store — e.g. SSH-only forges may key on fingerprint,
PGP-heavy ones on email.

`SignedIdentity` exposes format-specific identity material so a
Sigstore-aware forge implementing `verify_external` can express
policies like "signer SAN must match `https://accounts.google.com`
issuer plus `@company.com` email" or, for CI, "must be signed by
workflow `release.yml` on branch `main`".

## What lives where

| Concern                          | Owner                                                        |
|----------------------------------|--------------------------------------------------------------|
| Resolving HTTP identity           | Forge handler, before calling `serve_*`                      |
| Resolving SSH identity            | `SshAuth::authorize` in forge code                           |
| Loading branch-protection rules   | Forge — at `RepoAccess` construction, in `authorize_preliminary`, or per-ref via `PushContext` |
| Computing `PushKind` per ref      | Mizzle (via storage backend)                                 |
| Computing `new_commits` per ref   | Mizzle, lazily via `Comparison::new_commits`                 |
| Computing `dropped_commits`       | Mizzle, lazily via `Comparison::dropped_commits`             |
| Computing path-level `RefDiff`    | Mizzle, lazily via `Comparison::ref_diff`                    |
| Extracting commit metadata        | Mizzle (`inspect_quarantine`)                                |
| Reconstructing signed payload     | Mizzle (`sigverify.rs`), lazily at verify time               |
| Signature crypto (PGP/SSH/X.509)  | Mizzle, lazily via `Comparison::verify` (planned, Phase C)   |
| Resolving keys for a signer       | Forge (`verification_keys`)                                  |
| Sigstore / gitsign verification   | Forge (`verify_external`), reference adapter optional        |
| Advertising `push-cert` capability (planned) | Mizzle, only when `push_cert_nonce_seed` returns `Some`     |
| Parsing the push-cert block (planned) | Mizzle (`mizzle-proto`, `read_receive_request`)              |
| Nonce derivation + comparison (planned) | Mizzle, stateless HMAC against the forge-supplied seed       |
| Push-cert signature crypto (planned) | Mizzle, lazily via `Comparison::verify_push_cert`             |
| Requiring a push-cert at all (planned) | Forge (`authorize_push`, reads `Comparison::push_cert()`)     |
| DCO / sign-off / message regex    | Forge (`authorize_push`, reads `CommitInfo.message`)         |
| Path / size / submodule rules     | Forge (`authorize_push`, reads `Comparison::ref_diff` and `Comparison::read_blob`) |

## Failure model

- **Pack inspection fails** — the entire push is rejected with
  `pack inspection failed: …`. Proceeding without metadata could let a
  crafted pack bypass verification.
- **A signature verifier panics or errors internally** — that commit
  surfaces as `BadSignature` (treat as untrusted) on
  `Comparison::verify`. The forge decides whether to allow.
- **`verification_keys` returns no key for a signer** — that commit
  surfaces as `UnknownKey`. Same handling: the forge decides.
- **`verify_external` returns `None` for an unsupported format** —
  surfaces as `UnsupportedFormat`. The forge decides.
- **A `Comparison` accessor exceeds its configured cap** (e.g. a walk
  hits `max_reachable_commits`) — the accessor returns a structured
  error. The forge can treat this as a policy violation ("push too
  large") or as an infrastructure failure (rejected with a log line).
- **`authorize_push` returns `Err`** — the quarantine is discarded,
  every ref in the push receives `ng <refname> <reason>`, no refs are
  updated, no `post_receive` fires. Auth is all-or-nothing for the
  push, not per-ref.
- **The pack exceeds `max_pack_bytes`** — every ref receives
  `ng <refname> pack exceeds the maximum size of N bytes`; nothing is
  stored and auth is not consulted.
- **A ref moved since the client read it** (compare-and-swap failure at
  promote) — every ref receives `ng <refname> failed to update refs: …`,
  no ref moves, the quarantine is discarded, no `post_receive` fires.

## Cross-references

- [architecture.md](architecture.md) — high-level layers
- [dos-protection.md](dos-protection.md) — limits applied before auth runs
- [auth-implementation-plan.md](auth-implementation-plan.md) —
  staged work plan and example forge rules; the rules are implemented as
  integration tests in
  [`mizzle/tests/auth_rules.rs`](../mizzle/tests/auth_rules.rs)
- [lfs-backend-plan.md](lfs-backend-plan.md) — `authorize_lfs`
