//! Bounded spill artifact (senpi#8092 artifact-writer.ts): a spilled cell output keeps at most
//! `max_bytes` on disk, as the first `head_bytes` of the stream, an omitted-bytes marker and the
//! stream's tail, so a runaway cell cannot fill the disk with one artifact.
//!
//! Memory: once the head is full the writer keeps the stream's last `max_bytes - head - 512` bytes in a
//! [`TailBuffer`] (about 13 MiB at the defaults) so an overflow can be closed out without rereading the
//! file. The buffer holds only what was actually written, so a cell whose spilled output is smaller than
//! that holds that much, not the full allowance. Upstream's `artifact-writer.ts` keeps the same tail.
use super::{
    streaming_output::ARTIFACT_DEFAULT_HEAD_BYTES,
    streaming_output_buffer::{TailBuffer, truncate_head_bytes},
};
use std::{io::SeekFrom, path::PathBuf};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

pub const DEFAULT_ARTIFACT_MAX_BYTES: usize = 16 * 1024 * 1024;
const ARTIFACT_MARKER_RESERVE_BYTES: usize = 512;
/// Spilled chunks are written through a buffered writer, as upstream writes them through a buffered
/// Node WriteStream: a `spawn_blocking` write syscall per chunk is avoided while `close()` flushes
/// and shuts the file down before any reader receives `artifact_id`.
const ARTIFACT_WRITE_BUFFER_BYTES: usize = 64 * 1024;

pub struct BoundedArtifactWriter {
    file: tokio::io::BufWriter<tokio::fs::File>,
    max_bytes: usize,
    head_limit: usize,
    tail_limit: usize,
    total_bytes: usize,
    head_bytes: usize,
    head_full: bool,
    disk_bytes: usize,
    overflowed: bool,
    tail: Option<TailBuffer>,
}

impl BoundedArtifactWriter {
    pub async fn create(
        path: PathBuf,
        max_bytes: Option<usize>,
        head_bytes: Option<usize>,
    ) -> std::io::Result<Self> {
        let max_bytes = max_bytes.unwrap_or(DEFAULT_ARTIFACT_MAX_BYTES).max(1024);
        let head_limit = head_bytes
            .unwrap_or(ARTIFACT_DEFAULT_HEAD_BYTES)
            .min(max_bytes.saturating_sub(ARTIFACT_MARKER_RESERVE_BYTES));
        let tail_limit = max_bytes
            .saturating_sub(head_limit)
            .saturating_sub(ARTIFACT_MARKER_RESERVE_BYTES);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::io::BufWriter::with_capacity(
            ARTIFACT_WRITE_BUFFER_BYTES,
            tokio::fs::File::create(&path).await?,
        );
        Ok(Self {
            file,
            max_bytes,
            head_limit,
            tail_limit,
            total_bytes: 0,
            head_bytes: 0,
            head_full: head_limit == 0,
            disk_bytes: 0,
            overflowed: false,
            tail: None,
        })
    }

    pub async fn write(&mut self, chunk: &str) -> std::io::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let mut remainder = chunk;
        if !self.head_full {
            let head = truncate_head_bytes(chunk, self.head_limit - self.head_bytes);
            self.head_bytes += head.bytes;
            remainder = &chunk[head.text.len()..];
            if head.text.len() < chunk.len() || self.head_bytes >= self.head_limit {
                self.head_full = true;
            }
        }
        self.total_bytes += chunk.len();
        if self.head_full && !remainder.is_empty() {
            let tail_limit = self.tail_limit;
            self.tail
                .get_or_insert_with(|| TailBuffer::new(tail_limit))
                .append(remainder);
        }
        if self.overflowed {
            return Ok(());
        }
        if self.disk_bytes + chunk.len() <= self.max_bytes {
            self.file.write_all(chunk.as_bytes()).await?;
            self.disk_bytes += chunk.len();
            return Ok(());
        }
        let room = truncate_head_bytes(chunk, self.max_bytes - self.disk_bytes);
        if !room.text.is_empty() {
            self.file.write_all(room.text.as_bytes()).await?;
            self.disk_bytes += room.bytes;
        }
        self.overflowed = true;
        Ok(())
    }

    /// Flushes the artifact; an overflowed one is rewritten as head + omitted-bytes marker + tail.
    pub async fn close(mut self) -> std::io::Result<()> {
        if self.overflowed {
            let tail_text = self.tail.as_ref().map_or("", TailBuffer::text);
            let tail_bytes = tail_text.len();
            let omitted = self
                .total_bytes
                .saturating_sub(self.head_bytes)
                .saturating_sub(tail_bytes);
            let marker = format!(
                "\n[... {omitted} bytes omitted from artifact (kept {}B head + {tail_bytes}B tail of {}B total) ...]\n",
                self.head_bytes, self.total_bytes
            );
            self.file.flush().await?;
            self.file.get_ref().set_len(self.head_bytes as u64).await?;
            self.file
                .get_mut()
                .seek(SeekFrom::Start(self.head_bytes as u64))
                .await?;
            self.file.write_all(marker.as_bytes()).await?;
            self.file.write_all(tail_text.as_bytes()).await?;
        }
        self.file.flush().await?;
        self.file.shutdown().await
    }
}
