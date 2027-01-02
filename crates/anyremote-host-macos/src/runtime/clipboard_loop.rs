use crate::clipboard::{ClipboardSyncState, MacHostClipboard};
use anyremote_session::{
    clipboard_sync::{self, ClientStream, ClipboardFormat, FetchReply, OfferMessage, StreamOpen},
    read_message, write_message,
};
use std::{sync::Arc, time::Duration};

pub(super) fn spawn_clipboard_sync_task(
    connection: quinn::Connection,
) -> tokio::task::JoinHandle<()> {
    let state = Arc::new(ClipboardSyncState::new(Box::new(MacHostClipboard::new())));
    tokio::spawn(async move {
        let mut child_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        while let Ok(client_stream) = ClientStream::accept(&connection).await {
            let ClientStream::ClipboardSync(mut stream) = client_stream else {
                continue;
            };
            let state_cl = state.clone();
            let conn_cl = connection.clone();
            child_tasks.push(tokio::spawn(async move {
                let Ok(open) = stream.read_open().await else {
                    return;
                };
                match open {
                    StreamOpen::Offers => {
                        let (mut offer_send, mut offer_recv) = stream.into_parts();
                        let state_rx = state_cl.clone();
                        let conn_rx = conn_cl.clone();
                        let rx_task = tokio::spawn(async move {
                            while let Ok(msg) =
                                read_message::<_, OfferMessage>(&mut offer_recv).await
                            {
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
                                            let fetcher: crate::clipboard::HostFilePromiseFetcher =
                                                Arc::new(move |gen_id, idx, dest| {
                                                    rt_handle
                                                        .block_on(
                                                            clipboard_sync::stream_remote_file_to_path(
                                                                &conn_lazy, gen_id, idx, dest,
                                                            ),
                                                        )
                                                        .is_ok()
                                                });
                                            let _ = state_rx.apply_remote_file_promises(
                                                offer.generation,
                                                &items,
                                                fetcher,
                                            );
                                        } else if let Ok(paths) =
                                            clipboard_sync::fetch_remote_files_to_staging(&conn_rx, &offer, "anyremote-macos-host-clip", clipboard_sync::LAZY_FILE_PROMISE_THRESHOLD_BYTES).await
                                            && !paths.is_empty()
                                        {
                                            let _ = state_rx.apply_remote_files(&paths);
                                        }
                                        continue;
                                    }
                                    // Prefer Text > Image > Html > Rtf for direct pasteboard hydration.
                                    let preferred = [
                                        ClipboardFormat::Text,
                                        ClipboardFormat::Image,
                                        ClipboardFormat::Html,
                                        ClipboardFormat::Rtf,
                                    ]
                                    .into_iter()
                                    .find(|fmt| offer.formats.contains(fmt));
                                    if let Some(format) = preferred {
                                        let fetch_open = StreamOpen::FetchFormat {
                                            generation: offer.generation,
                                            format,
                                        };
                                        if let Ok(mut fetch) =
                                            clipboard_sync::Stream::open(&conn_rx, &fetch_open)
                                                .await
                                            && let Ok(FetchReply::Ok { size }) =
                                                read_message::<_, FetchReply>(fetch.recv_mut())
                                                    .await
                                            && size > 0
                                            && size <= format.max_bytes()
                                        {
                                            let mut buf = vec![0u8; size as usize];
                                            if fetch.recv_mut().read_exact(&mut buf).await.is_ok() {
                                                let _ = state_rx.apply_remote_format(format, &buf);
                                                fetch.complete();
                                            }
                                        }
                                    }
                                }
                            }
                        });

                        // macOS `NSPasteboard` has no kernel push notification; checking
                        // the integer `changeCount` every 250 ms is Apple's documented pattern.
                        let mut interval = tokio::time::interval(Duration::from_millis(250));
                        loop {
                            interval.tick().await;
                            if let Some(msg) = state_cl.poll_local_change()
                                && write_message(&mut offer_send, &msg).await.is_err()
                            {
                                break;
                            }
                        }
                        rx_task.abort();
                    }
                    StreamOpen::FetchFormat { generation, format } => {
                        if let Some(bytes) = state_cl.fetch_local_format(generation, format) {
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
                                write_message(stream.send_mut(), &FetchReply::Unavailable).await;
                            let _ = stream.send_mut().finish();
                            stream.complete();
                        }
                    }
                    StreamOpen::FetchFile {
                        generation,
                        index,
                        offset,
                    } => {
                        if let Some(path) = state_cl.fetch_local_file(generation, index)
                            && clipboard_sync::serve_local_file(&mut stream, &path, offset)
                                .await
                                .is_ok()
                        {
                            stream.complete();
                        } else {
                            let _ =
                                write_message(stream.send_mut(), &FetchReply::Unavailable).await;
                            let _ = stream.send_mut().finish();
                            stream.complete();
                        }
                    }
                }
            }));
        }
        for t in child_tasks {
            t.abort();
        }
    })
}
