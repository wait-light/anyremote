//! Bidirectional lazy clipboard synchronization over QUIC (`ARC1`).
//!
//! Clipboard copy announcements carry only lightweight metadata (available
//! format kinds or relative virtual-file descriptors). Actual format bytes and
//! virtual file streams are fetched on demand over disposable bidirectional
//! QUIC streams only when the remote peer pastes.

use crate::exchange::valid_relative_path;
use anyhow::{Context, Result, bail, ensure};
use quinn::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};

pub const MAGIC: &[u8; 4] = b"ARC1";
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_RICH_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = crate::exchange::MAX_IMAGE_BYTES;
pub const MAX_VIRTUAL_FILES: usize = 1024;
pub const MAX_VIRTUAL_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;
pub const LAZY_FILE_PROMISE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

const MAGIC_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);

/// Non-file clipboard format kinds synchronized via Win32 Delayed Rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardFormat {
    Text,
    Image,
    Html,
    Rtf,
}

impl ClipboardFormat {
    pub fn max_bytes(self) -> u64 {
        match self {
            Self::Text => MAX_TEXT_BYTES,
            Self::Image => MAX_IMAGE_BYTES,
            Self::Html | Self::Rtf => MAX_RICH_BYTES,
        }
    }
}

/// Metadata descriptor for one virtual file or directory offered on the
/// clipboard without transferring file bytes until paste time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualFileEntry {
    /// Forward-slash relative path validated by [`valid_relative_path`].
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Windows `FILETIME` (100-ns intervals since 1601-01-01 UTC), `0` if unknown.
    #[serde(default)]
    pub modified_filetime: u64,
    /// Filtered Win32 file attributes (directory / readonly / hidden / archive).
    #[serde(default)]
    pub attributes: u32,
}

/// Lightweight announcement emitted whenever a peer's local clipboard changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardOffer {
    /// Monotonic nonzero generation assigned by the offering peer.
    pub generation: u64,
    /// Offered non-file formats for delayed rendering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<ClipboardFormat>,
    /// Offered virtual files/directories for OLE `CFSTR_FILEDESCRIPTORW` +
    /// on-demand `CFSTR_FILECONTENTS` streaming.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<VirtualFileEntry>,
}

fn ancestor_prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(idx, _)| &path[..idx])
}

impl ClipboardOffer {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.generation != 0,
            "clipboard offer generation must be nonzero"
        );
        ensure!(
            !self.formats.is_empty() || !self.files.is_empty(),
            "clipboard offer must advertise at least one format or file"
        );
        ensure!(self.formats.len() <= 8, "too many clipboard formats");

        let mut seen_formats = HashSet::new();
        for format in &self.formats {
            ensure!(
                seen_formats.insert(*format),
                "duplicate clipboard format in offer"
            );
        }

        ensure!(
            self.files.len() <= MAX_VIRTUAL_FILES,
            "clipboard virtual file count exceeds limit"
        );
        if !self.files.is_empty() {
            ensure!(
                self.formats.is_empty(),
                "file clipboard offer cannot mix delayed-render formats"
            );
            let mut explicit_dirs = HashSet::new();
            let mut known_dirs = HashSet::new();
            let mut file_paths = HashSet::new();
            for entry in &self.files {
                ensure!(
                    valid_relative_path(&entry.rel_path),
                    "invalid virtual file relative path"
                );
                // Windows `FILEDESCRIPTORW.cFileName` holds 260 UTF-16 code units
                // including the terminating NUL.
                ensure!(
                    entry.rel_path.encode_utf16().count() < 260,
                    "virtual file relative path exceeds Win32 descriptor limit"
                );
                let folded = entry.rel_path.to_uppercase();
                if entry.is_dir {
                    ensure!(
                        entry.size == 0,
                        "directory virtual entry must have zero size"
                    );
                    ensure!(
                        !file_paths.contains(&folded) && explicit_dirs.insert(folded.clone()),
                        "duplicate or colliding virtual directory path"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        ensure!(
                            !file_paths.contains(prefix),
                            "virtual directory collides with file prefix"
                        );
                        known_dirs.insert(prefix.to_owned());
                    }
                    known_dirs.insert(folded);
                } else {
                    ensure!(
                        entry.size <= MAX_VIRTUAL_FILE_BYTES,
                        "virtual file size exceeds limit"
                    );
                    ensure!(
                        !known_dirs.contains(&folded) && file_paths.insert(folded.clone()),
                        "duplicate or colliding virtual file path"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        ensure!(
                            !file_paths.contains(prefix),
                            "virtual file collides with directory prefix"
                        );
                        known_dirs.insert(prefix.to_owned());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Messages carried in both directions over the persistent `Offers` stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfferMessage {
    Offer(ClipboardOffer),
    Clear,
}

impl OfferMessage {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Offer(offer) => offer.validate(),
            Self::Clear => Ok(()),
        }
    }
}

/// First message on every `ARC1` bidirectional QUIC stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamOpen {
    /// Persistent bidirectional offer-announcement channel (opened by client).
    Offers,
    /// On-demand format fetch for a specific offered `generation`.
    FetchFormat {
        generation: u64,
        format: ClipboardFormat,
    },
    /// On-demand virtual file byte stream for `generation` entry `index` from `offset`.
    FetchFile {
        generation: u64,
        index: u32,
        offset: u64,
    },
}

impl StreamOpen {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Offers => Ok(()),
            Self::FetchFormat { generation, .. } => {
                ensure!(*generation != 0, "fetch generation must be nonzero");
                Ok(())
            }
            Self::FetchFile {
                generation,
                index,
                offset,
            } => {
                ensure!(*generation != 0, "fetch generation must be nonzero");
                ensure!(
                    (*index as usize) < MAX_VIRTUAL_FILES,
                    "fetch file index exceeds limit"
                );
                ensure!(
                    *offset <= MAX_VIRTUAL_FILE_BYTES,
                    "fetch file offset exceeds limit"
                );
                Ok(())
            }
        }
    }
}

/// Response header written on `FetchFormat` and `FetchFile` streams before raw bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchReply {
    /// Exact remaining byte length follows directly on the stream, then FIN.
    Ok { size: u64 },
    /// Requested generation, format, or file is stale, unavailable, or denied.
    Unavailable,
}

/// One `ARC1` bidirectional QUIC stream. Incomplete streams reset on drop so
/// cancelled file pastes abort peer disk I/O immediately.
pub struct Stream {
    send: Option<SendStream>,
    recv: Option<RecvStream>,
    complete: bool,
}

impl Stream {
    pub async fn open(connection: &Connection, open: &StreamOpen) -> Result<Self> {
        open.validate()?;
        let (mut send, recv) = connection.open_bi().await?;
        send.set_priority(-8)?;
        send.write_all(MAGIC).await?;
        crate::write_message(&mut send, open).await?;
        Ok(Self {
            send: Some(send),
            recv: Some(recv),
            complete: false,
        })
    }

    pub(crate) fn from_accepted(send: SendStream, recv: RecvStream) -> Result<Self> {
        send.set_priority(-8)?;
        Ok(Self {
            send: Some(send),
            recv: Some(recv),
            complete: false,
        })
    }

    pub fn send_mut(&mut self) -> &mut SendStream {
        self.send
            .as_mut()
            .expect("clipboard sync send stream moved")
    }

    pub fn recv_mut(&mut self) -> &mut RecvStream {
        self.recv
            .as_mut()
            .expect("clipboard sync recv stream moved")
    }

    pub async fn read_open(&mut self) -> Result<StreamOpen> {
        let open: StreamOpen =
            tokio::time::timeout(HEADER_TIMEOUT, crate::read_message(self.recv_mut()))
                .await
                .context("clipboard sync stream open deadline expired")??;
        open.validate()?;
        Ok(open)
    }

    pub fn complete(&mut self) {
        self.complete = true;
    }

    pub fn into_parts(mut self) -> (SendStream, RecvStream) {
        self.complete = true;
        (
            self.send.take().expect("clipboard sync send stream moved"),
            self.recv.take().expect("clipboard sync recv stream moved"),
        )
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.complete {
            if let Some(send) = &mut self.send {
                let _ = send.reset(1u32.into());
            }
            if let Some(recv) = &mut self.recv {
                let _ = recv.stop(1u32.into());
            }
        }
    }
}

/// Demultiplexed client-initiated bidirectional QUIC stream accepted by the host.
pub enum ClientStream {
    Exchange(crate::exchange::Stream),
    ClipboardSync(Stream),
}

impl ClientStream {
    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, mut recv) = connection.accept_bi().await?;
        let mut magic = [0u8; 4];
        tokio::time::timeout(MAGIC_TIMEOUT, recv.read_exact(&mut magic))
            .await
            .context("client stream magic deadline expired")??;
        match &magic {
            crate::exchange::MAGIC => Ok(Self::Exchange(
                crate::exchange::Stream::from_accepted_after_magic(send, recv)?,
            )),
            MAGIC => Ok(Self::ClipboardSync(Stream::from_accepted(send, recv)?)),
            _ => bail!("unrecognized client stream magic"),
        }
    }
}

fn system_time_to_filetime(time: std::time::SystemTime) -> u64 {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| (d.as_secs().saturating_add(EPOCH_DIFF_SECS)).saturating_mul(10_000_000))
        .unwrap_or(0)
}

/// Builds validated `ARC1` virtual file descriptors and matching local paths
/// from a list of copied filesystem paths (files and/or directories).
pub fn build_virtual_file_entries(
    paths: &[std::path::PathBuf],
) -> (Vec<VirtualFileEntry>, Vec<std::path::PathBuf>) {
    let mut entries = Vec::new();
    let mut local_paths = Vec::new();
    let mut seen_upper = HashSet::new();

    for root in paths {
        if entries.len() >= MAX_VIRTUAL_FILES {
            break;
        }
        let Ok(meta) = std::fs::metadata(root) else {
            continue;
        };
        let Some(name) = root.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel = name.replace('\\', "/");
        collect_virtual_entry(
            root,
            &rel,
            &meta,
            &mut seen_upper,
            &mut entries,
            &mut local_paths,
        );
    }
    (entries, local_paths)
}

fn collect_virtual_entry(
    path: &std::path::Path,
    rel: &str,
    meta: &std::fs::Metadata,
    seen_upper: &mut HashSet<String>,
    entries: &mut Vec<VirtualFileEntry>,
    local_paths: &mut Vec<std::path::PathBuf>,
) {
    if entries.len() >= MAX_VIRTUAL_FILES {
        return;
    }
    if !valid_relative_path(rel) || rel.encode_utf16().count() >= 260 {
        return;
    }
    let upper = rel.to_uppercase();
    if !seen_upper.insert(upper) {
        return;
    }
    let modified_filetime = meta.modified().map(system_time_to_filetime).unwrap_or(0);
    if meta.is_dir() {
        entries.push(VirtualFileEntry {
            rel_path: rel.to_owned(),
            is_dir: true,
            size: 0,
            modified_filetime,
            attributes: 0x10,
        });
        local_paths.push(path.to_path_buf());
        if let Ok(rd) = std::fs::read_dir(path) {
            for child in rd.flatten() {
                if entries.len() >= MAX_VIRTUAL_FILES {
                    break;
                }
                let child_path = child.path();
                let Ok(child_meta) = std::fs::metadata(&child_path) else {
                    continue;
                };
                let Some(child_name) = child_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let child_rel = format!("{rel}/{}", child_name.replace('\\', "/"));
                collect_virtual_entry(
                    &child_path,
                    &child_rel,
                    &child_meta,
                    seen_upper,
                    entries,
                    local_paths,
                );
            }
        }
    } else if meta.is_file() && meta.len() <= MAX_VIRTUAL_FILE_BYTES {
        entries.push(VirtualFileEntry {
            rel_path: rel.to_owned(),
            is_dir: false,
            size: meta.len(),
            modified_filetime,
            attributes: 0x20,
        });
        local_paths.push(path.to_path_buf());
    }
}

/// Serves a local regular file over an opened `ARC1` `FetchFile` stream in bounded 64 KiB chunks.
pub async fn serve_local_file(
    stream: &mut Stream,
    path: &std::path::Path,
    offset: u64,
) -> Result<()> {
    use std::io::{Read as _, Seek as _};

    let meta = std::fs::metadata(path)?;
    ensure!(meta.is_file(), "requested clipboard entry is not a file");
    let total = meta.len();
    ensure!(offset <= total, "requested offset exceeds file size");
    let remaining = total - offset;

    let mut file = std::fs::File::open(path)?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))?;
    }
    crate::write_message(stream.send_mut(), &FetchReply::Ok { size: remaining }).await?;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut left = remaining;
    while left > 0 {
        let to_read = (left as usize).min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        stream.send_mut().write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    let _ = stream.send_mut().finish();
    Ok(())
}

/// Streams one remote virtual file from an active QUIC connection directly into `dest`
/// in bounded 64 KiB chunks (supports up to [`MAX_VIRTUAL_FILE_BYTES`]).
pub async fn stream_remote_file_to_path(
    conn: &Connection,
    generation: u64,
    index: u32,
    dest: &std::path::Path,
) -> Result<()> {
    use std::io::Write as _;

    let open = StreamOpen::FetchFile {
        generation,
        index,
        offset: 0,
    };
    let mut fetch = Stream::open(conn, &open).await?;
    let FetchReply::Ok { size } = crate::read_message::<_, FetchReply>(fetch.recv_mut()).await?
    else {
        bail!("remote clipboard file unavailable");
    };
    ensure!(
        size <= MAX_VIRTUAL_FILE_BYTES,
        "remote clipboard file exceeds protocol limit"
    );
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::File::create(dest)?;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut left = size;
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = fetch.recv_mut().read(&mut buf[..want]).await?.unwrap_or(0);
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        left -= n as u64;
    }
    out.flush()?;
    fetch.complete();
    Ok(())
}

/// Downloads a small remote clipboard file batch into a dedicated temporary staging
/// directory and returns the top-level staged paths ready to write into the OS pasteboard.
pub async fn fetch_remote_files_to_staging(
    conn: &Connection,
    offer: &ClipboardOffer,
    stage_prefix: &str,
    max_total_bytes: u64,
) -> Result<Vec<std::path::PathBuf>> {
    let total_bytes: u64 = offer
        .files
        .iter()
        .filter(|e| !e.is_dir)
        .try_fold(0u64, |acc, e| acc.checked_add(e.size))
        .unwrap_or(u64::MAX);
    ensure!(
        total_bytes <= max_total_bytes,
        "remote clipboard file batch exceeds auto-stage limit"
    );

    let stage_root = std::env::temp_dir().join(format!(
        "{stage_prefix}-{}-g{}",
        std::process::id(),
        offer.generation
    ));
    let _ = std::fs::remove_dir_all(&stage_root);
    std::fs::create_dir_all(&stage_root)?;

    let mut top_level = Vec::new();
    let mut seen_top = HashSet::new();

    for (idx, entry) in offer.files.iter().enumerate() {
        if !valid_relative_path(&entry.rel_path) {
            continue;
        }
        let dest = stage_root.join(&entry.rel_path);
        if let Some(first) = entry.rel_path.split('/').next()
            && seen_top.insert(first.to_owned())
        {
            top_level.push(stage_root.join(first));
        }
        if entry.is_dir {
            std::fs::create_dir_all(&dest)?;
            continue;
        }
        stream_remote_file_to_path(conn, offer.generation, idx as u32, &dest).await?;
    }
    Ok(top_level)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_offer_validates_formats_and_virtual_files() {
        let text_offer = ClipboardOffer {
            generation: 1,
            formats: vec![ClipboardFormat::Text, ClipboardFormat::Html],
            files: vec![],
        };
        text_offer.validate().unwrap();

        let empty = ClipboardOffer {
            generation: 1,
            formats: vec![],
            files: vec![],
        };
        assert!(empty.validate().is_err());

        let zero_gen = ClipboardOffer {
            generation: 0,
            formats: vec![ClipboardFormat::Text],
            files: vec![],
        };
        assert!(zero_gen.validate().is_err());

        let dup_format = ClipboardOffer {
            generation: 2,
            formats: vec![ClipboardFormat::Image, ClipboardFormat::Image],
            files: vec![],
        };
        assert!(dup_format.validate().is_err());

        let files_offer = ClipboardOffer {
            generation: 3,
            formats: vec![],
            files: vec![
                VirtualFileEntry {
                    rel_path: "项目".into(),
                    is_dir: true,
                    size: 0,
                    modified_filetime: 0,
                    attributes: 0x10,
                },
                VirtualFileEntry {
                    rel_path: "项目/报告.pdf".into(),
                    is_dir: false,
                    size: 12_345,
                    modified_filetime: 133_500_000_000_000_000,
                    attributes: 0x20,
                },
            ],
        };
        files_offer.validate().unwrap();

        let mixed = ClipboardOffer {
            generation: 4,
            formats: vec![ClipboardFormat::Text],
            files: files_offer.files.clone(),
        };
        assert!(mixed.validate().is_err());

        let bad_traversal = ClipboardOffer {
            generation: 5,
            formats: vec![],
            files: vec![VirtualFileEntry {
                rel_path: "../secret.txt".into(),
                is_dir: false,
                size: 10,
                modified_filetime: 0,
                attributes: 0,
            }],
        };
        assert!(bad_traversal.validate().is_err());

        let dup_case = ClipboardOffer {
            generation: 6,
            formats: vec![],
            files: vec![
                VirtualFileEntry {
                    rel_path: "Readme.md".into(),
                    is_dir: false,
                    size: 1,
                    modified_filetime: 0,
                    attributes: 0,
                },
                VirtualFileEntry {
                    rel_path: "README.MD".into(),
                    is_dir: false,
                    size: 2,
                    modified_filetime: 0,
                    attributes: 0,
                },
            ],
        };
        assert!(dup_case.validate().is_err());
    }

    #[test]
    fn stream_open_enforces_nonzero_generation_and_bounds() {
        StreamOpen::Offers.validate().unwrap();
        StreamOpen::FetchFormat {
            generation: 1,
            format: ClipboardFormat::Image,
        }
        .validate()
        .unwrap();
        assert!(
            StreamOpen::FetchFormat {
                generation: 0,
                format: ClipboardFormat::Text,
            }
            .validate()
            .is_err()
        );
        assert!(
            StreamOpen::FetchFile {
                generation: 1,
                index: MAX_VIRTUAL_FILES as u32,
                offset: 0,
            }
            .validate()
            .is_err()
        );
        StreamOpen::FetchFile {
            generation: 9,
            index: 0,
            offset: 4096,
        }
        .validate()
        .unwrap();
    }

    #[test]
    fn build_virtual_file_entries_expands_dirs_and_respects_protocol_validation() {
        let root = std::env::temp_dir().join(format!(
            "anyremote-session-vfile-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("docs");
        std::fs::create_dir_all(&sub).unwrap();
        let f1 = sub.join("report.txt");
        std::fs::write(&f1, b"hello world").unwrap();

        let (entries, paths) = build_virtual_file_entries(std::slice::from_ref(&sub));
        assert_eq!(entries.len(), 2);
        assert_eq!(paths.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].rel_path, "docs");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].rel_path, "docs/report.txt");
        assert_eq!(entries[1].size, 11);

        let offer = ClipboardOffer {
            generation: 1,
            formats: Vec::new(),
            files: entries,
        };
        offer
            .validate()
            .expect("generated offer must pass validation");
        let _ = std::fs::remove_dir_all(&root);
    }
}
