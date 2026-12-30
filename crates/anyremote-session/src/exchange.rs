//! Framing for one attachment-scoped exchange on a disposable QUIC stream.
//! Request metadata contains no filesystem paths. Bodies follow in manifest
//! order with a SHA-256 digest after each body, then a required stream FIN.
use anyhow::{Context, Result, ensure};
pub use quinn::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;

pub const MAGIC: &[u8; 4] = b"ARX1";
pub const MAX_TEXT: u64 = 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
pub const MAX_IMAGE_PIXELS_RGBA: u64 = 256 * 1024 * 1024;
pub const MAX_FILES: usize = 256;
pub const MAX_PATH_DEPTH: usize = 16;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Push,
    Pull,
}

/// Platform-neutral attachment-scoped clipboard or file exchange action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeAction {
    PushClipboard,
    PullClipboard,
    SendFiles(Vec<PathBuf>),
    DropFiles {
        paths: Vec<PathBuf>,
        client_point: Option<[i32; 2]>,
    },
}

/// Shared by a network exchange operation and its owning attachment actor.
///
/// Cancellation races with publication at a single explicit point, immediately
/// before the recipient mutates its clipboard. Already committed copies cannot
/// be undone.
#[derive(Clone)]
pub struct ExchangeScope {
    state: Arc<AtomicU8>,
    signal: watch::Sender<bool>,
}

impl Default for ExchangeScope {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(0)),
            signal: watch::channel(false).0,
        }
    }
}

impl ExchangeScope {
    pub fn cancel(&self) {
        if self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.signal.send_replace(true);
        }
    }

    /// Retires network work even when the payload's final commit was already
    /// sent. The recipient's completed clipboard publication is irreversible.
    pub fn revoke(&self) {
        self.state.store(1, Ordering::Release);
        self.signal.send_replace(true);
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            self.state.load(Ordering::Acquire) == 0,
            "exchange permission expired"
        );
        Ok(())
    }

    pub fn begin_publication(&self) -> Result<()> {
        self.state
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| anyhow::anyhow!("exchange cancelled before publication"))?;
        Ok(())
    }

    pub async fn cancelled(&self) {
        let mut signal = self.signal.subscribe();
        let _ = signal.wait_for(|cancelled| *cancelled).await;
    }

    pub async fn run<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        struct Guard<'a>(&'a ExchangeScope);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.revoke();
            }
        }
        let _guard = Guard(self);
        tokio::select! {
            biased;
            _ = self.cancelled() => anyhow::bail!("clipboard exchange cancelled"),
            result = tokio::time::timeout(Duration::from_secs(600), operation) => {
                result.context("clipboard exchange deadline expired")?
            }
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub attachment: u64,
    pub operation: u64,
    pub direction: Direction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_client_point: Option<[i32; 2]>,
}

/// Incomplete exchange streams are stopped in both directions. Control,
/// input and media on the authenticated connection keep their own lifetimes.
pub struct Stream {
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
    complete: bool,
}
impl Stream {
    pub async fn open(connection: &Connection, request: Request) -> Result<Self> {
        let (send, recv) = connection.open_bi().await?;
        let mut stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-10)?;
        stream.send.write_all(MAGIC).await?;
        crate::write_message(&mut stream.send, &request).await?;
        Ok(stream)
    }
    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, recv) = connection.accept_bi().await?;
        let stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-10)?;
        Ok(stream)
    }
    pub(crate) fn from_accepted_after_magic(
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Result<Self> {
        let stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-10)?;
        Ok(stream)
    }

    pub async fn read_request_body(&mut self) -> Result<Request> {
        let request: Request = crate::read_message(&mut self.recv).await?;
        ensure!(
            request.attachment != 0 && request.operation != 0,
            "invalid exchange identity"
        );
        if let Some([x, y]) = request.drop_client_point {
            ensure!(
                request.direction == Direction::Push
                    && (0..=32768).contains(&x)
                    && (0..=32768).contains(&y),
                "invalid exchange drop coordinates"
            );
        }
        Ok(request)
    }

    pub async fn request(&mut self) -> Result<Request> {
        let mut magic = [0; 4];
        self.recv.read_exact(&mut magic).await?;
        ensure!(&magic == MAGIC, "unrecognized exchange stream");
        self.read_request_body().await
    }
    pub async fn end(&mut self) -> Result<()> {
        ensure!(
            self.recv.read(&mut [0]).await?.is_none(),
            "trailing exchange bytes"
        );
        Ok(())
    }
    pub fn complete(&mut self) {
        self.complete = true;
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(1u32.into());
            let _ = self.recv.stop(1u32.into());
        }
    }
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Ready,
    Done,
    Refused,
    Failed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileItem {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Manifest {
    Text {
        size: u64,
    },
    Image {
        width: u32,
        height: u32,
        size: u64,
    },
    Files {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        directories: Vec<String>,
        files: Vec<FileItem>,
    },
}

pub fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.encode_utf16().count() > 255
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return false;
    }
    // DOS device names also resolve through a filename extension and accept
    // superscript digits. Reject these before reaching a platform file API.
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    !matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        base.strip_prefix(prefix).is_some_and(|n| {
            n.len() == 1 && n.as_bytes()[0].is_ascii_digit() || matches!(n, "¹" | "²" | "³")
        })
    })
}

pub fn valid_relative_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    let mut depth = 0usize;
    for segment in path.split('/') {
        depth += 1;
        if depth > MAX_PATH_DEPTH || !valid_name(segment) {
            return false;
        }
    }
    depth > 0
}

fn ancestor_prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(idx, _)| &path[..idx])
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Text { size } => ensure!(*size <= MAX_TEXT, "clipboard text exceeds limit"),
            Self::Image {
                width,
                height,
                size,
            } => {
                ensure!(
                    (1..=MAX_IMAGE_DIMENSION).contains(width)
                        && (1..=MAX_IMAGE_DIMENSION).contains(height),
                    "clipboard image dimensions out of range"
                );
                ensure!(
                    (1..=MAX_IMAGE_BYTES).contains(size),
                    "clipboard image byte size out of range"
                );
                let decoded_bytes = u64::from(*width)
                    .saturating_mul(u64::from(*height))
                    .saturating_mul(4);
                ensure!(
                    decoded_bytes <= MAX_IMAGE_PIXELS_RGBA,
                    "clipboard image pixel count exceeds limit"
                );
            }
            Self::Files { directories, files } => {
                let entry_count = directories.len().saturating_add(files.len());
                ensure!((1..=MAX_FILES).contains(&entry_count), "invalid file count");
                let mut explicit_dirs = HashSet::new();
                let mut known_dirs = HashSet::new();
                let mut file_paths = HashSet::new();
                for dir in directories {
                    ensure!(valid_relative_path(dir), "invalid directory path");
                    let folded = dir.to_uppercase();
                    ensure!(
                        explicit_dirs.insert(folded.clone()),
                        "duplicate directory path"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        known_dirs.insert(prefix.to_owned());
                    }
                    known_dirs.insert(folded);
                }
                let mut total = 0;
                for item in files {
                    ensure!(
                        valid_relative_path(&item.name),
                        "invalid or duplicate file name"
                    );
                    let folded = item.name.to_uppercase();
                    ensure!(
                        !known_dirs.contains(&folded) && file_paths.insert(folded.clone()),
                        "invalid or duplicate file name"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        ensure!(
                            !file_paths.contains(prefix),
                            "file path collides with directory prefix"
                        );
                        known_dirs.insert(prefix.to_owned());
                    }
                    ensure!(item.size <= MAX_BYTES - total, "file byte limit exceeded");
                    total += item.size;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exchange_accepts_only_bounded_unique_ordinary_file_names() {
        for name in [
            "",
            ".",
            "..",
            "name.",
            "bad ",
            "../other",
            r"a\b",
            "C:thing",
            "a:b",
            "bad?",
            "nUL.txt",
            "CON .log",
            "LPT¹.csv",
            "com9",
            "conout$",
        ] {
            assert!(!valid_name(name), "{name}");
        }
        assert!(valid_name("文档 🎶.txt"));
        assert!(valid_relative_path("目录/子目录/文档 🎶.txt"));
        assert!(!valid_relative_path("/目录/a.txt"));
        assert!(!valid_relative_path("目录/a.txt/"));
        assert!(!valid_relative_path("目录//a.txt"));
        assert!(!valid_relative_path(r"目录\a.txt"));
        assert!(!valid_relative_path("目录/../a.txt"));
        let too_deep = vec!["dir"; MAX_PATH_DEPTH + 1].join("/");
        assert!(!valid_relative_path(&too_deep));

        let item = |name: &str, size| FileItem {
            name: name.into(),
            size,
        };
        assert!(Manifest::Text { size: MAX_TEXT + 1 }.validate().is_err());
        assert!(
            Manifest::Image {
                width: 64,
                height: 64,
                size: 128,
            }
            .validate()
            .is_ok()
        );
        for bad_img in [
            Manifest::Image {
                width: 0,
                height: 64,
                size: 128,
            },
            Manifest::Image {
                width: MAX_IMAGE_DIMENSION + 1,
                height: 64,
                size: 128,
            },
            Manifest::Image {
                width: 64,
                height: 64,
                size: 0,
            },
            Manifest::Image {
                width: 64,
                height: 64,
                size: MAX_IMAGE_BYTES + 1,
            },
        ] {
            assert!(bad_img.validate().is_err());
        }

        for (directories, files) in [
            (vec![], vec![]),
            (vec![], vec![item("a", MAX_BYTES), item("b", 1)]),
            (vec![], vec![item("FILE", 1), item("file", 0)]),
            (vec![], vec![item("a", 1); MAX_FILES + 1]),
            (vec!["dir".into()], vec![item("DIR", 1)]),
            (vec![], vec![item("dir", 1), item("dir/child.txt", 1)]),
            (vec!["dir/sub".into()], vec![item("DIR", 1)]),
        ] {
            assert!(Manifest::Files { directories, files }.validate().is_err());
        }
        assert!(
            Manifest::Files {
                directories: vec!["空文件夹".into(), "项目/空子目录".into()],
                files: vec![item("empty.txt", 0), item("项目/测试.bin", MAX_BYTES),],
            }
            .validate()
            .is_ok()
        );
    }
}
