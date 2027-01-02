use super::MacEmbeddedEvent;
use crate::clipboard::MacClipboardBackend;
use anyremote_client_core::platform::ClipboardBackend;
use anyremote_session::{
    clipboard_sync::{self, ClipboardFormat, FetchReply, OfferMessage, StreamOpen},
    media::VideoFrame,
    read_message,
    uac::ServerStream,
    write_message,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

pub(super) fn spawn_client_server_stream_task(
    connection: quinn::Connection,
    video_tx: mpsc::Sender<VideoFrame>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let clipboard = Arc::new(Mutex::new(MacClipboardBackend::new()));

        // Run optional `ARC1` clipboard-sync setup independently so hosts that do
        // not expose `ARC1` (e.g. Windows host) never block or abort the
        // `ServerStream::accept` loop that receives `ARV2` persistent video streams.
        let clip_conn = connection.clone();
        let clip_backend = clipboard.clone();
        let clip_on_event = on_event.clone();
        let clipboard_task = tokio::spawn(async move {
            let Ok(offers_stream) =
                clipboard_sync::Stream::open(&clip_conn, &StreamOpen::Offers).await
            else {
                return;
            };
            let (mut offer_send, mut offer_recv) = offers_stream.into_parts();

            let conn_rx = clip_conn.clone();
            let cb_rx = clip_backend.clone();
            let ev_rx = clip_on_event;
            let rx_task = tokio::spawn(async move {
                while let Ok(msg) = read_message::<_, OfferMessage>(&mut offer_recv).await {
                    if let OfferMessage::Offer(offer) = msg {
                        if !offer.files.is_empty() {
                            let total_bytes: u64 = offer
                                .files
                                .iter()
                                .filter(|e| !e.is_dir)
                                .try_fold(0u64, |acc, e| acc.checked_add(e.size))
                                .unwrap_or(u64::MAX);
                            let all_top_files = offer
                                .files
                                .iter()
                                .all(|e| !e.is_dir && !e.rel_path.contains('/'));
                            if total_bytes > clipboard_sync::LAZY_FILE_PROMISE_THRESHOLD_BYTES
                                && all_top_files
                            {
                                let items: Vec<(u32, String)> = offer
                                    .files
                                    .iter()
                                    .enumerate()
                                    .map(|(i, e)| (i as u32, e.rel_path.clone()))
                                    .collect();
                                let conn_lazy = conn_rx.clone();
                                let rt_handle = tokio::runtime::Handle::current();
                                let fetcher: crate::clipboard::ClientFilePromiseFetcher =
                                    Arc::new(move |gen_id, idx, dest| {
                                        rt_handle
                                            .block_on(clipboard_sync::stream_remote_file_to_path(
                                                &conn_lazy, gen_id, idx, dest,
                                            ))
                                            .is_ok()
                                    });
                                let _ = cb_rx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .write_local_file_promises(offer.generation, &items, fetcher);
                            } else if let Ok(paths) = clipboard_sync::fetch_remote_files_to_staging(
                                &conn_rx,
                                &offer,
                                "anyremote-macos-client-clip",
                                clipboard_sync::LAZY_FILE_PROMISE_THRESHOLD_BYTES,
                            )
                            .await
                                && !paths.is_empty()
                            {
                                let _ = cb_rx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .write_local_file_paths(&paths);
                            }
                            let _ = cb_rx
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .publish_remote_offer(offer.clone());
                            ev_rx(MacEmbeddedEvent::ClipboardOffer(offer));
                            continue;
                        }
                        let preferred = [
                            ClipboardFormat::Text,
                            ClipboardFormat::Image,
                            ClipboardFormat::Html,
                            ClipboardFormat::Rtf,
                        ]
                        .into_iter()
                        .find(|fmt| offer.formats.contains(fmt));
                        if let Some(format) = preferred {
                            let open = StreamOpen::FetchFormat {
                                generation: offer.generation,
                                format,
                            };
                            if let Ok(mut fetch) =
                                clipboard_sync::Stream::open(&conn_rx, &open).await
                                && let Ok(FetchReply::Ok { size }) =
                                    read_message::<_, FetchReply>(fetch.recv_mut()).await
                                && size > 0
                                && size <= format.max_bytes()
                            {
                                let mut buf = vec![0u8; size as usize];
                                if fetch.recv_mut().read_exact(&mut buf).await.is_ok() {
                                    fetch.complete();
                                    let _ = cb_rx
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .write_local_format(format, &buf);
                                }
                            }
                        }
                        let _ = cb_rx
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .publish_remote_offer(offer.clone());
                        ev_rx(MacEmbeddedEvent::ClipboardOffer(offer));
                    }
                }
            });

            let cb_tx = clip_backend;
            let tx_task = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                loop {
                    interval.tick().await;
                    let next_msg = cb_tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .poll_local_offer();
                    if let Some(msg) = next_msg
                        && write_message(&mut offer_send, &msg).await.is_err()
                    {
                        break;
                    }
                }
            });

            tokio::select! {
                _ = rx_task => {},
                _ = tx_task => {},
            }
        });

        // Demultiplex host-initiated bidirectional streams (`ARV2` persistent video & `ARC1` clipboard).
        while let Ok(server_stream) = ServerStream::accept(&connection).await {
            match server_stream {
                ServerStream::Video(mut video_rx) => {
                    let v_tx_stream = video_tx.clone();
                    tokio::spawn(async move {
                        while let Ok(Some(frame)) =
                            video_rx.recv_frame(Duration::from_secs(10)).await
                        {
                            let mapping_id = frame.header.mapping_id;
                            if v_tx_stream.send(frame).await.is_err() {
                                break;
                            }
                            if video_rx.ack_frame(mapping_id).await.is_err() {
                                break;
                            }
                        }
                    });
                }
                ServerStream::ClipboardSync(mut stream) => {
                    let cb_srv = clipboard.clone();
                    tokio::spawn(async move {
                        let Ok(open) = stream.read_open().await else {
                            return;
                        };
                        match open {
                            StreamOpen::FetchFormat { generation, format } => {
                                let bytes = {
                                    let guard = cb_srv.lock().unwrap_or_else(|e| e.into_inner());
                                    guard
                                        .cached_local_format(generation, format)
                                        .or_else(|| guard.read_local_format(format).ok())
                                        .unwrap_or_default()
                                };
                                if !bytes.is_empty() {
                                    let reply = FetchReply::Ok {
                                        size: bytes.len() as u64,
                                    };
                                    if write_message(stream.send_mut(), &reply).await.is_ok()
                                        && stream.send_mut().write_all(&bytes).await.is_ok()
                                    {
                                        let _ = stream.send_mut().finish();
                                        stream.complete();
                                    }
                                } else {
                                    let _ =
                                        write_message(stream.send_mut(), &FetchReply::Unavailable)
                                            .await;
                                    let _ = stream.send_mut().finish();
                                    stream.complete();
                                }
                            }
                            StreamOpen::FetchFile {
                                generation,
                                index,
                                offset,
                            } => {
                                let path = cb_srv
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .cached_local_file(generation, index);
                                if let Some(path) = path
                                    && clipboard_sync::serve_local_file(&mut stream, &path, offset)
                                        .await
                                        .is_ok()
                                {
                                    stream.complete();
                                } else {
                                    let _ =
                                        write_message(stream.send_mut(), &FetchReply::Unavailable)
                                            .await;
                                    let _ = stream.send_mut().finish();
                                    stream.complete();
                                }
                            }
                            _ => {
                                let _ = write_message(stream.send_mut(), &FetchReply::Unavailable)
                                    .await;
                                let _ = stream.send_mut().finish();
                                stream.complete();
                            }
                        }
                    });
                }
                _ => {}
            }
        }
        clipboard_task.abort();
    })
}
