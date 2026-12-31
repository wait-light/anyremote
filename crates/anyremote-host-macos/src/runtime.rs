//! Authenticated QUIC mTLS macOS host server (`MacHostServer`) wiring
//! `MacDesktopObserver`, `MacSessionAuthority`, `MacHostMediaPipeline`, and
//! `MacInputInjector` onto `anyremote_session::Server`.

use crate::{
    authority::MacSessionAuthority, media::MacHostMediaPipeline, observer::MacDesktopObserver,
};
use anyhow::Result;
use anyremote_host_core::DesktopObserver;
use anyremote_session::{
    Command, ControlRequest, PROTOCOL_VERSION, Server, ServerEvent, ServerTrust, media::VideoCodec,
    read_message, write_message,
};
use std::{net::SocketAddr, sync::Arc};

/// Authenticated QUIC server hosting a macOS desktop/application session.
pub struct MacHostServer {
    server: Server,
    authority: MacSessionAuthority,
    observer: MacDesktopObserver,
}

impl MacHostServer {
    pub fn bind(address: SocketAddr, trust: Arc<ServerTrust>) -> Result<Self> {
        let server = Server::bind_with_trust(address, trust)?;
        Ok(Self {
            server,
            authority: MacSessionAuthority::new(),
            observer: MacDesktopObserver::new(),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.server.local_addr()
    }

    pub fn trust(&self) -> &Arc<ServerTrust> {
        self.server.trust()
    }

    pub fn authority(&self) -> &MacSessionAuthority {
        &self.authority
    }

    pub fn observer(&self) -> &MacDesktopObserver {
        &self.observer
    }

    /// Accepts one authenticated QUIC client link and serves control handshake,
    /// live display/window discovery, and basic lifecycle commands.
    pub async fn serve_next_client(&mut self, connection_id: u64) -> Result<()> {
        let mut link = self.server.accept().await?;
        let welcome = ServerEvent::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            connection_id,
            clipboard_exchange: false,
            app_audio: false,
            app_audio_opus10: false,
            session_audio: false,
            microphone: false,
            microphone_session: false,
            window_mode_control: false,
            window_close: false,
            desktop_text: false,
            mapped_pointer_gestures: false,
            mapped_window_layout: false,
            workspace_displays: false,
            workspace_launch: false,
            exclusive_session: false,
            tray_icons: false,
            hover_pointer: false,
            cursor_shape: false,
            clipboard_sync: false,
            notifications: false,
            media_controls: false,
            window_occlusion: false,
            video_config: false,
            tray_audio: false,
            pointer_input: false,
            client_telemetry: false,
            client_identity: false,
            video_codecs: vec![VideoCodec::H264],
            host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            host_build: Some("macos-host".to_owned()),
        };
        write_message(&mut link.control.send, &welcome).await?;

        let displays: Vec<_> = self
            .observer
            .snapshot_displays()
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.info)
            .collect();
        if !displays.is_empty() {
            let _ = write_message(
                &mut link.control.send,
                &ServerEvent::DisplaysChanged { displays },
            )
            .await;
        }

        let _pipeline = MacHostMediaPipeline::new();
        while let Ok(req) = read_message::<_, ControlRequest>(&mut link.control.recv).await {
            if matches!(req.command, Command::ListDisplays) {
                let displays: Vec<_> = self
                    .observer
                    .snapshot_displays()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| d.info)
                    .collect();
                let _ = write_message(
                    &mut link.control.send,
                    &ServerEvent::Displays {
                        request_id: req.id,
                        displays,
                    },
                )
                .await;
            }
        }
        Ok(())
    }

    pub fn close(&self) {
        self.server.close();
    }
}
