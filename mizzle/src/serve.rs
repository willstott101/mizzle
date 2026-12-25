use crate::auth::{run_comparison, ComparisonOptions};
use crate::auth_types::PushRef;
use crate::backend::{PackMetadata, StorageBackend};
use crate::command::{read_command, Command};
use crate::traits::RepoAccess;
use crate::{fetch, ls_refs, receive};
use futures_lite::{AsyncRead, AsyncWrite};
use gix::ObjectId;
use gix_packetline::async_io::encode::{flush_to_write, text_to_write};
use gix_packetline::async_io::StreamingPeekableIter;
pub use mizzle_proto::limits::ProtocolLimits;
use piper::{Reader, Writer};
use std::future::Future;
use std::pin::Pin;
use tracing::{error, info};

pub struct GitResponse {
    pub status_code: u16,
    pub content_type: Option<String>,
    pub reader: Option<Reader>,
    pub body: Option<String>,
}

#[macro_export]
macro_rules! res_try {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(error) => {
                error!("{}:{} res_try error: {:#}", file!(), line!(), error);
                return GitResponse {
                    reader: None,
                    body: Some(format!("internal error: {:#}", error)),
                    status_code: 500,
                    content_type: Some("text/plain".to_string()),
                };
            }
        }
    };
}

pub type SpawnFut = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Shared receive-pack info/refs response (protocol-version-agnostic).
async fn recv_pack_info_refs<A, B>(
    spawn: &impl Fn(SpawnFut),
    access: &A,
    backend: &B,
    repo_id: &A::RepoId,
) -> GitResponse
where
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId>,
{
    if access.auto_init() {
        res_try!(backend.init_repo(repo_id).await);
    }
    let repo = res_try!(backend.open(repo_id).await);
    let snapshot = res_try!(backend.list_refs(&repo).await);
    let refs = snapshot.as_receive_pack();
    let (reader, writer) = piper::pipe(4096);
    spawn(Box::pin(async move {
        let mut w = writer;
        let result: anyhow::Result<()> = async {
            text_to_write(b"# service=git-receive-pack", &mut w).await?;
            flush_to_write(&mut w).await?;
            receive::info_refs_receive_pack_task(refs, &mut w).await?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            error!("recv_pack_info_refs write error: {:#}", e);
        }
    }));
    GitResponse {
        status_code: 200,
        content_type: Some("application/x-git-receive-pack-advertisement".to_string()),
        reader: Some(reader),
        body: None,
    }
}

/// Build a `Vec<PushRef<'_>>` from `RefUpdate`s using the supplied kind classifier.
fn build_push_refs<'a>(
    updates: &'a [crate::backend::RefUpdate],
    mut kind: impl FnMut(&crate::backend::RefUpdate) -> crate::auth_types::PushKind,
) -> Vec<PushRef<'a>> {
    updates
        .iter()
        .map(|u| PushRef {
            refname: &u.refname,
            kind: kind(u),
            old_oid: u.old_oid,
            new_oid: u.new_oid,
        })
        .collect()
}

/// Async variant of [`build_push_refs`] that queries the backend for each
/// ref's [`PushKind`](crate::auth_types::PushKind).
async fn build_push_refs_async<'a, B: StorageBackend>(
    updates: &'a [crate::backend::RefUpdate],
    backend: &B,
    repo: &B::Repo,
) -> Vec<PushRef<'a>> {
    let mut out = Vec::with_capacity(updates.len());
    for u in updates {
        let kind = backend.compute_push_kind(repo, u).await;
        out.push(PushRef {
            refname: &u.refname,
            kind,
            old_oid: u.old_oid,
            new_oid: u.new_oid,
        });
    }
    out
}

/// Existing ref tips, used as exclusion set when computing `new_commits`.
async fn existing_ref_tips<B: StorageBackend>(
    backend: &B,
    repo: &B::Repo,
    push_refs: &[PushRef<'_>],
) -> Vec<ObjectId> {
    let snapshot = match backend.list_refs(repo).await {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let pushed: std::collections::HashSet<&str> = push_refs.iter().map(|r| r.refname).collect();
    let mut out = Vec::new();
    for r in &snapshot.refs {
        if pushed.contains(r.name.as_str()) {
            // The push is updating this ref — we must NOT include the
            // existing tip in the exclusion set, otherwise the new commits
            // walk would always be empty for fast-forwards.
            continue;
        }
        out.push(r.oid);
        if let Some(p) = r.peeled {
            out.push(p);
        }
    }
    out
}

/// Outcome of [`run_push`]: everything needed to report status to the client
/// and to run `post_receive`.
struct PushOutcome {
    /// One entry per ref update, in request order: `None` = ok, `Some` = ng reason.
    report: Vec<(String, Option<String>)>,
    /// `Some` when the refs were updated, carrying what `post_receive` needs.
    accepted: Option<AcceptedPush>,
}

struct AcceptedPush {
    kinds: Vec<crate::auth_types::PushKind>,
    pack_meta: Option<PackMetadata>,
    existing: Vec<ObjectId>,
}

fn reject_all(ref_updates: &[crate::backend::RefUpdate], msg: &str) -> PushOutcome {
    PushOutcome {
        report: ref_updates
            .iter()
            .map(|u| (u.refname.clone(), Some(msg.to_string())))
            .collect(),
        accepted: None,
    }
}

/// The push pipeline after preliminary auth: quarantine the pack, classify
/// and authorise against a view that includes the quarantined objects, then
/// promote (or discard) the quarantine.
///
/// Internal failures return `Err`; anything the client should see as a
/// rejection (auth, oversized pack, bad pack, stale ref) is an `ng` entry in
/// the returned report.
///
/// Takes `access` and `push_ctx` by value and hands `access` back.  They are
/// only borrowed inside the synchronous auth call, never across an await, so
/// the future is `Send` without requiring them to be `Sync`.
async fn run_push<A, B, R>(
    access: A,
    backend: &B,
    repo: &B::Repo,
    ref_updates: &[crate::backend::RefUpdate],
    push_ctx: A::PushContext,
    pack: R,
    limits: &ProtocolLimits,
) -> (A, anyhow::Result<PushOutcome>)
where
    A: RepoAccess,
    B: StorageBackend<RepoId = A::RepoId>,
    R: AsyncRead + Unpin + Send,
{
    let staged = match stage_push(backend, repo, ref_updates, pack, limits).await {
        Ok(Ok(staged)) => staged,
        Ok(Err(rejected)) => return (access, Ok(rejected)),
        Err(e) => return (access, Err(e)),
    };

    let empty_meta = PackMetadata {
        objects: Vec::new(),
    };
    let auth_result = run_comparison(
        &access,
        backend,
        staged.view.as_ref().unwrap_or(repo),
        staged.pack_meta.as_ref().unwrap_or(&empty_meta),
        push_refs_with_kinds(ref_updates, staged.kinds.clone()),
        staged.existing.clone(),
        ComparisonOptions::default(),
        |comp| access.authorize_push(&push_ctx, comp),
    );

    let result = finish_push(backend, repo, ref_updates, staged, auth_result).await;
    (access, result)
}

/// A push that has been quarantined and classified, awaiting the auth
/// decision.
struct StagedPush<B: StorageBackend> {
    quarantine: Option<B::Quarantine>,
    /// Quarantine view; `None` when the push carried no objects.
    view: Option<B::Repo>,
    pack_meta: Option<PackMetadata>,
    kinds: Vec<crate::auth_types::PushKind>,
    existing: Vec<ObjectId>,
}

/// Quarantine the pack and classify the ref updates against the quarantine
/// view.  `Ok(Err(outcome))` is a rejection to report to the client.
async fn stage_push<B, R>(
    backend: &B,
    repo: &B::Repo,
    ref_updates: &[crate::backend::RefUpdate],
    pack: R,
    limits: &ProtocolLimits,
) -> anyhow::Result<Result<StagedPush<B>, PushOutcome>>
where
    B: StorageBackend,
    R: AsyncRead + Unpin + Send,
{
    let pack = receive::LimitedPackReader::new(pack, limits.max_pack_bytes);
    let quarantine = match backend.quarantine_pack(repo, pack).await {
        Ok(q) => q,
        Err(e) => {
            if let Some(too_large) = receive::PackTooLarge::find(&e) {
                return Ok(Err(reject_all(ref_updates, &too_large.to_string())));
            }
            return Err(e.context("quarantining pack"));
        }
    };

    // Everything up to the auth decision reads through a view that includes
    // the quarantined objects.
    let mut view = None;
    let mut pack_meta = None;
    if let Some(q) = &quarantine {
        match backend.quarantine_view(repo, q).await {
            Ok(v) => view = Some(v),
            Err(e) => {
                discard_opt(backend, quarantine).await;
                return Err(e.context("opening quarantine view"));
            }
        }
        // If inspection fails, reject the push — proceeding without
        // metadata could let a crafted pack bypass metadata-based checks.
        match backend.inspect_quarantine(q).await {
            Ok(meta) => pack_meta = Some(meta),
            Err(e) => {
                error!("pack inspection failed: {:#}", e);
                drop(view);
                discard_opt(backend, quarantine).await;
                return Ok(Err(reject_all(
                    ref_updates,
                    &format!("pack inspection failed: {e:#}"),
                )));
            }
        }
    }

    let read_repo = view.as_ref().unwrap_or(repo);
    let push_refs = build_push_refs_async(ref_updates, backend, read_repo).await;
    let existing = existing_ref_tips(backend, read_repo, &push_refs).await;
    let kinds = push_refs.into_iter().map(|r| r.kind).collect();
    Ok(Ok(StagedPush {
        quarantine,
        view,
        pack_meta,
        kinds,
        existing,
    }))
}

/// Act on the auth decision: promote (or plain ref update) on success,
/// discard on rejection.
async fn finish_push<B: StorageBackend>(
    backend: &B,
    repo: &B::Repo,
    ref_updates: &[crate::backend::RefUpdate],
    staged: StagedPush<B>,
    auth_result: Result<(), String>,
) -> anyhow::Result<PushOutcome> {
    let StagedPush {
        quarantine,
        view,
        pack_meta,
        kinds,
        existing,
    } = staged;
    drop(view);

    if let Err(msg) = auth_result {
        discard_opt(backend, quarantine).await;
        return Ok(reject_all(ref_updates, &msg));
    }

    let updated = match quarantine {
        Some(q) => backend.promote(repo, q, ref_updates).await,
        None => backend.update_refs(repo, ref_updates).await,
    };
    if let Err(e) = updated {
        error!("ref update failed: {:#}", e);
        return Ok(reject_all(
            ref_updates,
            &format!("failed to update refs: {e:#}"),
        ));
    }

    Ok(PushOutcome {
        report: ref_updates
            .iter()
            .map(|u| (u.refname.clone(), None))
            .collect(),
        accepted: Some(AcceptedPush {
            kinds,
            pack_meta,
            existing,
        }),
    })
}

/// Pair each ref update with an already-computed push kind.
fn push_refs_with_kinds(
    ref_updates: &[crate::backend::RefUpdate],
    kinds: Vec<crate::auth_types::PushKind>,
) -> Vec<PushRef<'_>> {
    ref_updates
        .iter()
        .zip(kinds)
        .map(|(u, kind)| PushRef {
            refname: &u.refname,
            kind,
            old_oid: u.old_oid,
            new_oid: u.new_oid,
        })
        .collect()
}

async fn discard_opt<B: StorageBackend>(backend: &B, quarantine: Option<B::Quarantine>) {
    if let Some(q) = quarantine {
        backend.discard(q).await;
    }
}

/// Build the `post_receive` future for an accepted push, against the live
/// repository.  Not `async` itself: the returned future is `'static`, so
/// callers don't hold `&A` across an await.
fn post_receive<A, B>(
    access: &A,
    backend: &B,
    repo: &B::Repo,
    ref_updates: &[crate::backend::RefUpdate],
    accepted: AcceptedPush,
) -> crate::traits::PostReceiveFut
where
    A: RepoAccess,
    B: StorageBackend,
{
    let push_refs = push_refs_with_kinds(ref_updates, accepted.kinds);
    let empty_meta = PackMetadata {
        objects: Vec::new(),
    };
    run_comparison(
        access,
        backend,
        repo,
        accepted.pack_meta.as_ref().unwrap_or(&empty_meta),
        push_refs,
        accepted.existing,
        ComparisonOptions::default(),
        |comp| access.post_receive(comp),
    )
}

/// Shared receive-pack POST response (protocol-version-agnostic).
async fn recv_pack_post<T, A, B>(
    spawn: impl Fn(SpawnFut),
    access: A,
    backend: B,
    repo_id: A::RepoId,
    limits: &ProtocolLimits,
    body: T,
) -> GitResponse
where
    T: AsyncRead + Unpin + Send,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId> + Clone,
{
    let (ref_updates, mut body) = res_try!(receive::read_receive_request(body, limits).await);

    // Preliminary auth check: refnames + old/new oid + cheap PushKind.
    // This runs before any pack data is read; on rejection the pack is only
    // read to be thrown away.
    let preliminary_refs = build_push_refs(&ref_updates, receive::preliminary_push_kind);
    let push_ctx = match access.authorize_preliminary(&preliminary_refs) {
        Ok(c) => c,
        Err(msg) => {
            receive::drain_rejected_body(&mut body).await;
            return report_response(spawn, reject_all(&ref_updates, &msg).report);
        }
    };

    // Open the repo handle once for the remainder of this request.
    let repo = res_try!(backend.open(&repo_id).await);

    let (access, outcome) = run_push(
        access,
        &backend,
        &repo,
        &ref_updates,
        push_ctx,
        &mut body,
        limits,
    )
    .await;
    let outcome = res_try!(outcome);
    if outcome.accepted.is_none() {
        receive::drain_rejected_body(&mut body).await;
    }

    let (reader, writer) = piper::pipe(4096);
    spawn(Box::pin(async move {
        let mut w = writer;
        if let Err(e) = receive::write_report(&outcome.report, &mut w).await {
            error!("receive-pack report write error: {:#}", e);
        }
        drop(w);
        if let Some(accepted) = outcome.accepted {
            // Build the future first so `&access` isn't held across the await.
            let fut = post_receive(&access, &backend, &repo, &ref_updates, accepted);
            fut.await;
        }
    }));

    GitResponse {
        status_code: 200,
        content_type: Some("application/x-git-receive-pack-result".to_string()),
        reader: Some(reader),
        body: None,
    }
}

fn report_response(spawn: impl Fn(SpawnFut), report: Vec<(String, Option<String>)>) -> GitResponse {
    let (reader, writer) = piper::pipe(4096);
    spawn(Box::pin(async move {
        let mut w = writer;
        if let Err(e) = receive::write_report(&report, &mut w).await {
            error!("rejection write error: {:#}", e);
        }
    }));
    GitResponse {
        status_code: 200,
        content_type: Some("application/x-git-receive-pack-result".to_string()),
        reader: Some(reader),
        body: None,
    }
}

/// Writes the v1 upload-pack ref advertisement (refs + capabilities + flush).
/// Does NOT write the HTTP preamble (`# service=git-upload-pack` + flush).
pub async fn upload_pack_v1_refs(
    refs: &[(ObjectId, String)],
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
    let caps = b"side-band-64k ofs-delta shallow filter agent=mizzle/dev";
    if refs.is_empty() {
        let mut line = b"0000000000000000000000000000000000000000 capabilities^{}".to_vec();
        line.push(0);
        line.extend_from_slice(caps);
        text_to_write(&line, &mut *writer).await?;
    } else {
        let mut first = true;
        for (oid, name) in refs {
            let mut line = Vec::new();
            line.extend_from_slice(oid.to_hex().to_string().as_bytes());
            line.push(b' ');
            line.extend_from_slice(name.as_bytes());
            if first {
                line.push(0);
                line.extend_from_slice(caps);
                first = false;
            }
            text_to_write(&line, &mut *writer).await?;
        }
    }
    flush_to_write(&mut *writer).await?;
    Ok(())
}

async fn info_refs_upload_pack_v1_task(refs: Vec<(ObjectId, String)>, mut writer: Writer) {
    let result: anyhow::Result<()> = async {
        text_to_write(b"# service=git-upload-pack", &mut writer).await?;
        flush_to_write(&mut writer).await?;
        upload_pack_v1_refs(&refs, &mut writer).await?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        error!("info_refs_upload_pack_v1_task error: {:#}", e);
    }
}

/// Serve a git request using protocol v1 (for clients that do not send
/// `Git-Protocol: version=2`).  Handles upload-pack in v1 format; receive-pack
/// is protocol-version-agnostic and is handled identically to v2.
pub async fn serve_git_protocol_1<T, A, B, S>(
    spawn: S,
    access: A,
    backend: B,
    protocol_path: Box<str>,
    query_string: Box<str>,
    content_type: Box<str>,
    limits: &ProtocolLimits,
    body: T,
) -> GitResponse
where
    T: AsyncRead + Unpin + Send,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId> + Clone,
    S: Fn(SpawnFut),
{
    let repo_id = access.repo_id().clone();

    info!("GIT/v1 {:?} {}", repo_id, protocol_path);

    // Receive-pack discovery: GET /info/refs?service=git-receive-pack
    if protocol_path.as_ref() == "info/refs"
        && query_string
            .split('&')
            .any(|kv| kv == "service=git-receive-pack")
    {
        return recv_pack_info_refs(&spawn, &access, &backend, &repo_id).await;
    }

    // Upload-pack discovery: GET /info/refs?service=git-upload-pack
    if protocol_path.as_ref() == "info/refs"
        && query_string
            .split('&')
            .any(|kv| kv == "service=git-upload-pack")
    {
        if access.auto_init() {
            res_try!(backend.init_repo(&repo_id).await);
        }
        let repo = res_try!(backend.open(&repo_id).await);
        let snapshot = res_try!(backend.list_refs(&repo).await);
        let refs = snapshot.as_upload_pack_v1();
        let (reader, writer) = piper::pipe(4096);
        spawn(Box::pin(info_refs_upload_pack_v1_task(refs, writer)));
        return GitResponse {
            status_code: 200,
            content_type: Some("application/x-git-upload-pack-advertisement".to_string()),
            reader: Some(reader),
            body: None,
        };
    }

    // Receive-pack: POST /git-receive-pack
    if protocol_path.as_ref() == "git-receive-pack" {
        if content_type.as_ref() != "application/x-git-receive-pack-request" {
            return GitResponse {
                status_code: 400,
                content_type: None,
                reader: None,
                body: Some(
                    "Expected content type application/x-git-receive-pack-request".to_string(),
                ),
            };
        }
        return recv_pack_post(spawn, access, backend, repo_id, limits, body).await;
    }

    // Upload-pack: POST /git-upload-pack
    if protocol_path.as_ref() == "git-upload-pack" {
        if content_type.as_ref() != "application/x-git-upload-pack-request" {
            return GitResponse {
                status_code: 400,
                content_type: None,
                reader: None,
                body: Some(
                    "Expected content type application/x-git-upload-pack-request".to_string(),
                ),
            };
        }
        let repo = res_try!(backend.open(&repo_id).await);
        let mut args = res_try!(fetch::read_fetch_args_v1(body, limits).await);
        for refname in &args.want_refs {
            if let Ok(Some(oid)) = backend.resolve_ref(&repo, refname.as_str()).await {
                args.want.push(oid);
            }
        }
        let (reader, writer) = piper::pipe(4096);
        spawn(Box::pin(async move {
            let mut w = writer;
            if let Err(e) = fetch::perform_fetch_v1(&backend, &repo, &args, &mut w).await {
                error!("perform_fetch_v1 error: {:#}", e);
            }
        }));
        return GitResponse {
            status_code: 200,
            content_type: None,
            reader: Some(reader),
            body: None,
        };
    }

    GitResponse {
        status_code: 404,
        content_type: None,
        reader: None,
        body: None,
    }
}

pub async fn serve_git_protocol_2<T, A, B, S>(
    spawn: S,
    access: A,
    backend: B,
    protocol_path: Box<str>,
    query_string: Box<str>,
    content_type: Box<str>,
    limits: &ProtocolLimits,
    body: T,
) -> GitResponse
where
    T: AsyncRead + Unpin + Send,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId> + Clone,
    S: Fn(SpawnFut),
{
    let repo_id = access.repo_id().clone();

    info!("GIT {:?} {}", repo_id, protocol_path);

    // Receive-pack discovery: GET /info/refs?service=git-receive-pack
    if protocol_path.as_ref() == "info/refs"
        && query_string
            .split('&')
            .any(|kv| kv == "service=git-receive-pack")
    {
        return recv_pack_info_refs(&spawn, &access, &backend, &repo_id).await;
    }

    // Upload-pack discovery: GET /info/refs
    if protocol_path.as_ref() == "info/refs" {
        let (reader, writer) = piper::pipe(4096);
        spawn(Box::pin(info_refs_task(writer)));
        return GitResponse {
            status_code: 200,
            content_type: Some("application/x-git-upload-pack-advertisement".to_string()),
            reader: Some(reader),
            body: None,
        };
    }

    // Receive-pack: POST /git-receive-pack
    if protocol_path.as_ref() == "git-receive-pack" {
        if content_type.as_ref() != "application/x-git-receive-pack-request" {
            return GitResponse {
                status_code: 400,
                content_type: None,
                reader: None,
                body: Some(
                    "Expected content type application/x-git-receive-pack-request".to_string(),
                ),
            };
        }
        return recv_pack_post(spawn, access, backend, repo_id, limits, body).await;
    }

    // Upload-pack: POST /git-upload-pack
    if protocol_path.as_ref() == "git-upload-pack" {
        if content_type.as_ref() != "application/x-git-upload-pack-request" {
            return GitResponse {
                status_code: 400,
                content_type: Some("application/x-git-upload-pack-advertisement".to_string()),
                reader: None,
                body: Some(
                    "Expected content type application/x-git-upload-pack-request".to_string(),
                ),
            };
        }

        let mut parser = StreamingPeekableIter::new(body, &[], false);
        let command = res_try!(read_command(&mut parser).await);
        match command {
            Command::ListRefs => {
                let args = res_try!(ls_refs::read_lsrefs_args(&mut parser, limits).await);
                let repo = res_try!(backend.open(&repo_id).await);
                let snapshot = res_try!(backend.list_refs(&repo).await);
                let (reader, writer) = piper::pipe(4096);
                spawn(Box::pin(async move {
                    let mut w = writer;
                    if let Err(e) = ls_refs::perform_listrefs(&snapshot, &args, &mut w).await {
                        error!("perform_listrefs error: {:#}", e);
                    }
                }));
                return GitResponse {
                    status_code: 200,
                    content_type: None,
                    reader: Some(reader),
                    body: None,
                };
            }
            Command::Empty => (),
            Command::Fetch => {
                let repo = res_try!(backend.open(&repo_id).await);
                let mut args = res_try!(fetch::read_fetch_args(&mut parser, limits).await);
                // Resolve any want-ref names to OIDs and add to wants.
                for refname in &args.want_refs {
                    if let Ok(Some(oid)) = backend.resolve_ref(&repo, refname.as_str()).await {
                        args.want.push(oid);
                    }
                }
                info!("FETCH: {:?}", args);
                let (reader, writer) = piper::pipe(4096);
                spawn(Box::pin(async move {
                    let mut w = writer;
                    if let Err(e) = fetch::perform_fetch(&backend, &repo, &args, &mut w).await {
                        error!("perform_fetch error: {:#}", e);
                    }
                }));
                return GitResponse {
                    status_code: 200,
                    content_type: None,
                    reader: Some(reader),
                    body: None,
                };
            }
        }
    }

    GitResponse {
        status_code: 404,
        content_type: None,
        reader: None,
        body: None,
    }
}

/// Writes the v2 capability advertisement (version 2, agent, ls-refs, fetch).
/// Does NOT write the HTTP preamble (`# service=git-upload-pack` + flush).
pub async fn capability_advertisement_v2(
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
    text_to_write(b"version 2", &mut *writer).await?;
    text_to_write(b"agent=mizzle/dev", &mut *writer).await?;
    text_to_write(b"ls-refs=unborn", &mut *writer).await?;
    text_to_write(
        b"fetch=ref-in-want wait-for-done shallow filter",
        &mut *writer,
    )
    .await?;
    flush_to_write(&mut *writer).await?;
    Ok(())
}

async fn info_refs_task(mut writer: Writer) {
    let result: anyhow::Result<()> = async {
        text_to_write(b"# service=git-upload-pack", &mut writer).await?;
        flush_to_write(&mut writer).await?;
        capability_advertisement_v2(&mut writer).await?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        error!("info_refs_task error: {:#}", e);
    }
}

/// Serve an upload-pack session over separate read/write halves.
///
/// This is the core logic used by the SSH transport. The caller is responsible
/// for providing the read and write sides and for any post-protocol cleanup
/// (e.g. sending SSH exit-status).
pub async fn serve_upload_pack<R, W, A, B>(
    access: A,
    backend: &B,
    reader: R,
    writer: &mut W,
    version: u32,
    limits: &ProtocolLimits,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId>,
{
    let repo_id = access.repo_id().clone();

    if access.auto_init() {
        backend.init_repo(&repo_id).await?;
    }

    let repo = backend.open(&repo_id).await?;

    if version >= 2 {
        info!("upload-pack v2 {:?}", repo_id);
        capability_advertisement_v2(writer).await?;

        let mut parser = StreamingPeekableIter::new(reader, &[], false);
        loop {
            let command = match read_command(&mut parser).await {
                Ok(cmd) => cmd,
                Err(_) => break, // EOF — client disconnected after final command
            };
            match command {
                Command::ListRefs => {
                    let args = ls_refs::read_lsrefs_args(&mut parser, limits).await?;
                    let snapshot = backend.list_refs(&repo).await?;
                    ls_refs::perform_listrefs(&snapshot, &args, writer).await?;
                }
                Command::Fetch => {
                    let mut args = fetch::read_fetch_args(&mut parser, limits).await?;
                    for refname in &args.want_refs {
                        if let Ok(Some(oid)) = backend.resolve_ref(&repo, refname.as_str()).await {
                            args.want.push(oid);
                        }
                    }
                    info!("FETCH: {:?}", args);
                    fetch::perform_fetch(backend, &repo, &args, writer).await?;
                }
                Command::Empty => break,
            }
        }
    } else {
        info!("upload-pack v1 {:?}", repo_id);
        let snapshot = backend.list_refs(&repo).await?;
        let refs = snapshot.as_upload_pack_v1();
        upload_pack_v1_refs(&refs, writer).await?;

        let mut args = fetch::read_fetch_args_v1(reader, limits).await?;
        for refname in &args.want_refs {
            if let Ok(Some(oid)) = backend.resolve_ref(&repo, refname.as_str()).await {
                args.want.push(oid);
            }
        }
        fetch::perform_fetch_v1(backend, &repo, &args, writer).await?;
    }

    Ok(())
}

/// Serve a receive-pack session over separate read/write halves.
///
/// This is the core logic used by the SSH transport. The caller is responsible
/// for providing the read and write sides and for any post-protocol cleanup
/// (e.g. sending SSH exit-status).
pub async fn serve_receive_pack<R, W, A, B>(
    access: A,
    backend: &B,
    reader: R,
    writer: &mut W,
    limits: &ProtocolLimits,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId>,
{
    let repo_id = access.repo_id().clone();
    info!("receive-pack {:?}", repo_id);

    if access.auto_init() {
        backend.init_repo(&repo_id).await?;
    }

    let repo = backend.open(&repo_id).await?;

    // Advertise refs (no HTTP preamble).
    let snapshot = backend.list_refs(&repo).await?;
    let refs = snapshot.as_receive_pack();
    receive::info_refs_receive_pack_task(refs, writer).await?;

    // Read the ref update commands (the reader is left positioned at the pack).
    let (ref_updates, reader) = receive::read_receive_request(reader, limits).await?;

    // Preliminary auth check, before any pack data is read.
    let preliminary_refs = build_push_refs(&ref_updates, receive::preliminary_push_kind);
    let push_ctx = match access.authorize_preliminary(&preliminary_refs) {
        Ok(c) => c,
        Err(msg) => {
            receive::write_report(&reject_all(&ref_updates, &msg).report, writer).await?;
            return Ok(());
        }
    };

    let (access, outcome) = run_push(
        access,
        backend,
        &repo,
        &ref_updates,
        push_ctx,
        reader,
        limits,
    )
    .await;
    let outcome = outcome?;
    receive::write_report(&outcome.report, writer).await?;
    if let Some(accepted) = outcome.accepted {
        let fut = post_receive(&access, backend, &repo, &ref_updates, accepted);
        fut.await;
    }

    Ok(())
}

/// Compile-time check: the receive-pack future is `Send` for any `Send`
/// `RepoAccess`, so transports can `tokio::spawn` it.  (The SSH transport
/// does; it sits behind a feature that is not always built.)
#[allow(dead_code)]
fn assert_serve_receive_pack_is_send<R, W, A, B>(
    access: A,
    backend: &B,
    reader: R,
    writer: &mut W,
    limits: &ProtocolLimits,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
    A: RepoAccess + Send + 'static,
    B: StorageBackend<RepoId = A::RepoId>,
{
    fn is_send<T: Send>(_: &T) {}
    let fut = serve_receive_pack(access, backend, reader, writer, limits);
    is_send(&fut);
}
