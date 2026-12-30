use crate::{
    clipboard::{self, Content, Received},
    files::{self, SourceBatch, Staged},
    image_codec::{self, ClipboardImage},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    exchange::{
        CHUNK, Connection, Direction, ExchangeAction, ExchangeScope, Manifest, Request, Status,
        Stream,
    },
    read_message, write_message,
};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Semaphore,
};
#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
async fn progress<T, E: Into<anyhow::Error>>(
    future: impl Future<Output = Result<T, E>>,
) -> Result<T> {
    tokio::time::timeout(IO_TIMEOUT, future)
        .await
        .context("clipboard exchange stopped making progress")?
        .map_err(Into::into)
}

pub use ExchangeAction as Action;
pub use ExchangeScope as Scope;

#[derive(Clone)]
pub struct Exchange {
    retained: Arc<Mutex<Option<tempfile::TempDir>>>,
    native: Arc<Semaphore>,
    medium_worker_flag: Option<&'static str>,
}
impl Default for Exchange {
    fn default() -> Self {
        Self {
            retained: Arc::default(),
            native: Arc::new(Semaphore::new(1)),
            medium_worker_flag: None,
        }
    }
}
impl Exchange {
    pub fn with_medium_worker(flag: &'static str) -> Self {
        let use_worker = crate::worker::current_process_has_ui_access();
        Self {
            retained: Arc::default(),
            native: Arc::new(Semaphore::new(1)),
            medium_worker_flag: use_worker.then_some(flag),
        }
    }
    async fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let slot = self
            .native
            .clone()
            .try_acquire_owned()
            .context("previous clipboard operation still running")?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            job()
        })
        .await?
    }
    async fn source(&self, paths: Option<Vec<PathBuf>>, scope: &Scope) -> Result<Source> {
        let scope = scope.clone();
        let worker_flag = self.medium_worker_flag;
        self.blocking(move || {
            scope.check()?;
            let content = match (paths, worker_flag) {
                (Some(files), _) => Content::Files(files),
                (None, Some(flag)) => crate::worker::read(flag, &scope)?,
                (None, None) => clipboard::read(&scope)?,
            };
            let source = match content {
                Content::Text(s) => Source::Text(s),
                Content::Image(image) => Source::Image(image),
                Content::Files(paths) => Source::Files(files::sources(paths)?),
            };
            scope.check()?;
            Ok(source)
        })
        .await
    }
    async fn publish(&self, received: Received, scope: &Scope) -> Result<Option<Vec<PathBuf>>> {
        let scope = scope.clone();
        let retained = self.retained.clone();
        let worker_flag = self.medium_worker_flag;
        self.blocking(move || {
            match worker_flag {
                Some(flag) => crate::worker::publish(flag, &received, &scope)?,
                None => clipboard::publish(&received, &scope)?,
            }
            let mut guard = retained
                .lock()
                .map_err(|_| anyhow::anyhow!("clipboard storage unavailable"))?;
            match received {
                Received::Files(batch) => {
                    let paths = batch.paths;
                    *guard = Some(batch.directory);
                    Ok(Some(paths))
                }
                Received::Text(_) | Received::Image(_) => {
                    *guard = None;
                    Ok(None)
                }
            }
        })
        .await
    }
}

enum Source {
    Text(String),
    Image(ClipboardImage),
    Files(SourceBatch),
}
async fn send_body(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncRead + Unpin),
    size: u64,
) -> Result<()> {
    let mut digest = Sha256::new();
    let mut bytes = vec![0; CHUNK];
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        progress(reader.read_exact(&mut bytes[..count])).await?;
        digest.update(&bytes[..count]);
        progress(writer.write_all(&bytes[..count])).await?;
        remaining -= count as u64;
    }
    ensure!(
        reader.read(&mut bytes[..1]).await? == 0,
        "source file grew during transfer"
    );
    progress(writer.write_all(&digest.finalize())).await?;
    Ok(())
}

async fn receive_body(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    size: u64,
) -> Result<()> {
    let mut digest = Sha256::new();
    let mut bytes = vec![0; CHUNK];
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        progress(reader.read_exact(&mut bytes[..count])).await?;
        digest.update(&bytes[..count]);
        progress(writer.write_all(&bytes[..count])).await?;
        remaining -= count as u64;
    }
    let mut expected = [0u8; 32];
    progress(reader.read_exact(&mut expected)).await?;
    ensure!(
        digest.finalize()[..] == expected,
        "clipboard content checksum mismatch"
    );
    writer.flush().await?;
    Ok(())
}

async fn send(
    stream: &mut Stream,
    source: Source,
    scope: &Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    match source {
        Source::Text(text) => {
            let size = text.len() as u64;
            write_message(&mut stream.send, &Manifest::Text { size }).await?;
            send_body(&mut stream.send, &mut text.as_bytes(), size).await?;
        }
        Source::Image(image) => {
            let size = image.png.len() as u64;
            write_message(
                &mut stream.send,
                &Manifest::Image {
                    width: image.width,
                    height: image.height,
                    size,
                },
            )
            .await?;
            send_body(&mut stream.send, &mut image.png.as_slice(), size).await?;
        }
        Source::Files(batch) => {
            let manifest = Manifest::Files {
                directories: batch.directories,
                files: batch.files.iter().map(|f| f.item.clone()).collect(),
            };
            write_message(&mut stream.send, &manifest).await?;
            for file in batch.files {
                send_body(
                    &mut stream.send,
                    &mut tokio::fs::File::from_std(file.file),
                    file.item.size,
                )
                .await?;
            }
        }
    }
    // The receiver accepts only a clean FIN after the complete body. Cancel
    // before this boundary resets the stream; afterwards wait for its ACK.
    verify().await?;
    scope.begin_publication()?;
    stream.send.finish()?;
    Ok(())
}

async fn receive(stream: &mut Stream) -> Result<Received> {
    let manifest: Manifest = progress(read_message(&mut stream.recv)).await?;
    manifest.validate()?;
    let received = match manifest {
        Manifest::Text { size } => {
            let mut bytes = Vec::with_capacity(size as usize);
            receive_body(&mut stream.recv, &mut bytes, size).await?;
            let text = String::from_utf8(bytes)?;
            ensure!(
                !text.contains('\0'),
                "invalid embedded NUL in clipboard text"
            );
            Received::Text(text)
        }
        Manifest::Image {
            width,
            height,
            size,
        } => {
            let mut bytes = Vec::with_capacity(size as usize);
            receive_body(&mut stream.recv, &mut bytes, size).await?;
            let image =
                tokio::task::spawn_blocking(move || image_codec::decode_png(&bytes)).await??;
            ensure!(
                image.width == width && image.height == height,
                "clipboard PNG dimensions differ from manifest"
            );
            Received::Image(image)
        }
        Manifest::Files { directories, files } => {
            let mut batch = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut batch = Staged::new()?;
                for dir in &directories {
                    batch.create_dir(dir)?;
                }
                Ok(batch)
            })
            .await??;
            for item in files {
                let (next, file) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let file = batch.create(&item.name)?;
                    Ok((batch, file))
                })
                .await??;
                batch = next;
                receive_body(
                    &mut stream.recv,
                    &mut tokio::fs::File::from_std(file),
                    item.size,
                )
                .await?;
            }
            Received::Files(batch)
        }
    };
    progress(stream.end()).await?;
    Ok(received)
}

async fn expect(stream: &mut Stream, want: Status) -> Result<()> {
    let status: Status = progress(read_message(&mut stream.recv)).await?;
    ensure!(
        status == want,
        "peer declined or could not complete clipboard exchange"
    );
    Ok(())
}
async fn ack(stream: &mut Stream, status: Status) -> Result<()> {
    write_message(&mut stream.send, &status).await?;
    stream.send.finish()?;
    Ok(())
}

pub async fn client(
    connection: Connection,
    exchange: Exchange,
    scope: Scope,
    attachment: u64,
    operation: u64,
    action: Action,
) -> Result<()> {
    scope
        .run(async {
            let direction = if matches!(action, Action::PullClipboard) {
                Direction::Pull
            } else {
                Direction::Push
            };
            let drop_client_point = match &action {
                Action::DropFiles { client_point, .. } => *client_point,
                _ => None,
            };
            let mut stream = Stream::open(
                &connection,
                Request {
                    attachment,
                    operation,
                    direction,
                    drop_client_point,
                },
            )
            .await?;
            expect(&mut stream, Status::Ready).await?;
            match action {
                Action::PullClipboard => {
                    let data = receive(&mut stream).await?;
                    exchange.publish(data, &scope).await?;
                    ack(&mut stream, Status::Done).await?;
                }
                action => {
                    let paths = match action {
                        Action::SendFiles(paths) | Action::DropFiles { paths, .. } => Some(paths),
                        Action::PushClipboard | Action::PullClipboard => None,
                    };
                    let source = exchange.source(paths, &scope).await?;
                    send(&mut stream, source, &scope, async || Ok(())).await?;
                    expect(&mut stream, Status::Done).await?;
                    stream.end().await?;
                }
            }
            stream.complete();
            Ok(())
        })
        .await
}

pub async fn server(
    stream: Stream,
    direction: Direction,
    exchange: Exchange,
    scope: Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    server_with_drop(stream, direction, exchange, scope, verify, async |_| {}).await
}

pub async fn server_with_drop(
    mut stream: Stream,
    direction: Direction,
    exchange: Exchange,
    scope: Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
    on_files_published: impl AsyncFnOnce(Vec<PathBuf>),
) -> Result<()> {
    scope
        .run(async {
            write_message(&mut stream.send, &Status::Ready).await?;
            match direction {
                Direction::Push => {
                    let data = receive(&mut stream).await?;
                    verify().await?;
                    let published_files = exchange.publish(data, &scope).await?;
                    if let Some(paths) = published_files {
                        on_files_published(paths).await;
                    }
                    ack(&mut stream, Status::Done).await?;
                }
                Direction::Pull => {
                    let source = exchange.source(None, &scope).await?;
                    send(&mut stream, source, &scope, verify).await?;
                    expect(&mut stream, Status::Done).await?;
                    stream.end().await?;
                }
            }
            stream.complete();
            Ok(())
        })
        .await
}
