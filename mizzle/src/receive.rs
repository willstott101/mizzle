use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use anyhow::{Context, Result};
use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite};
use gix_packetline::async_io::encode::{flush_to_write, text_to_write};

pub use mizzle_proto::receive::{preliminary_push_kind, read_receive_request};

/// Error returned (wrapped in an `io::Error`) by a pack stream that exceeded
/// [`ProtocolLimits::max_pack_bytes`](crate::serve::ProtocolLimits).
#[derive(Debug, thiserror::Error)]
#[error("pack exceeds the maximum size of {limit} bytes")]
pub struct PackTooLarge {
    pub limit: u64,
}

impl PackTooLarge {
    /// Find a `PackTooLarge` anywhere in an error chain, including inside an
    /// `io::Error` (whose `source()` does not expose its payload).
    pub fn find(err: &anyhow::Error) -> Option<&PackTooLarge> {
        err.chain().find_map(|e| {
            e.downcast_ref::<PackTooLarge>().or_else(|| {
                e.downcast_ref::<io::Error>()
                    .and_then(|io| io.get_ref())
                    .and_then(|inner| inner.downcast_ref::<PackTooLarge>())
            })
        })
    }
}

/// Wraps the pushed pack stream and fails with [`PackTooLarge`] once more
/// than `limit` bytes have been read.
pub(crate) struct LimitedPackReader<R> {
    inner: R,
    limit: Option<u64>,
    read: u64,
}

impl<R> LimitedPackReader<R> {
    pub(crate) fn new(inner: R, limit: Option<u64>) -> Self {
        Self {
            inner,
            limit,
            read: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LimitedPackReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let n = match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(n)) => n,
            other => return other,
        };
        this.read += n as u64;
        if let Some(limit) = this.limit {
            if this.read > limit {
                return Poll::Ready(Err(io::Error::other(PackTooLarge { limit })));
            }
        }
        Poll::Ready(Ok(n))
    }
}

/// How much of a rejected push's remaining body [`drain_rejected_body`] reads.
const MAX_REJECTED_DRAIN_BYTES: u64 = 64 * 1024 * 1024;

/// Read and throw away what is left of a rejected push's HTTP request body.
///
/// Replying while the client is still uploading makes the HTTP server close
/// the connection, and the close can destroy the reply before the client has
/// read it: the user sees "RPC failed" instead of the rejection reason.
/// Nothing is buffered or stored.  Past [`MAX_REJECTED_DRAIN_BYTES`] we stop,
/// so a client can't make us read forever; it may then miss the reason.
pub(crate) async fn drain_rejected_body(mut body: impl AsyncRead + Unpin) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut drained = 0u64;
    while drained < MAX_REJECTED_DRAIN_BYTES {
        match body.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => drained += n as u64,
        }
    }
}

/// Streams pack data from an async reader to a temporary file, without
/// buffering the entire pack in memory.  Returns the temp file (auto-deleted
/// on drop), or `None` if no data was received.
///
/// Intended for [`StorageBackend::quarantine_pack`](crate::backend::StorageBackend::quarantine_pack)
/// implementations that need a local file to index.  `temp_dir` picks the
/// directory (e.g. one on the same filesystem as the repository, so the
/// result can be renamed into place); `None` uses the system temp dir.
pub async fn stage_pack<R: AsyncRead + Unpin>(
    mut reader: R,
    temp_dir: Option<&Path>,
) -> Result<Option<tempfile::NamedTempFile>> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("mizzle_pack_");
    let temp = if let Some(dir) = temp_dir {
        builder.tempfile_in(dir)
    } else {
        builder.tempfile()
    }
    .context("creating temp file for pack staging")?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    // Write synchronously — the temp file is local disk backed by page cache,
    // so individual writes won't block the executor meaningfully.
    let mut file = temp
        .as_file()
        .try_clone()
        .context("cloning temp file handle")?;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        std::io::Write::write_all(&mut file, &buf[..n])
            .context("writing pack data to temp file")?;
    }

    if total == 0 {
        return Ok(None);
    }

    Ok(Some(temp))
}

/// Writes the receive-pack `report-status` result: `unpack ok` followed by
/// one `ok <ref>` or `ng <ref> <reason>` line per ref update.
pub async fn write_report(
    report: &[(String, Option<String>)],
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    text_to_write(b"unpack ok", &mut *writer).await?;
    for (refname, rejection) in report {
        let line = match rejection {
            None => format!("ok {refname}"),
            // A pkt-line is a single line: fold multi-line backend errors.
            Some(reason) => format!("ng {refname} {}", reason.replace('\n', "; ")),
        };
        text_to_write(line.as_bytes(), &mut *writer).await?;
    }
    flush_to_write(&mut *writer).await?;
    Ok(())
}

/// Writes the receive-pack ref advertisement to `writer`.  Expects pre-gathered
/// refs (e.g. from [`StorageBackend::list_refs`] via
/// [`RefsSnapshot::as_receive_pack`](crate::backend::RefsSnapshot::as_receive_pack)).
pub async fn info_refs_receive_pack_task(
    refs: Vec<(gix::ObjectId, String)>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    let caps = b"report-status delete-refs ofs-delta agent=mizzle/dev";
    if refs.is_empty() {
        // Empty repo: advertise capabilities only.
        let null_oid = "0000000000000000000000000000000000000000";
        let mut line = Vec::new();
        line.extend_from_slice(null_oid.as_bytes());
        line.extend_from_slice(b" capabilities^{}");
        line.push(b'\0');
        line.extend_from_slice(caps);
        text_to_write(&line, &mut *writer).await?;
    } else {
        let mut first = true;
        for (oid, name) in &refs {
            let mut line = Vec::new();
            line.extend_from_slice(oid.to_hex().to_string().as_bytes());
            line.push(b' ');
            line.extend_from_slice(name.as_bytes());
            if first {
                line.push(b'\0');
                line.extend_from_slice(caps);
                first = false;
            }
            text_to_write(&line, &mut *writer).await?;
        }
    }
    flush_to_write(&mut *writer).await?;
    Ok(())
}
