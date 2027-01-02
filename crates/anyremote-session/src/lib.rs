//! Internal session protocol, ownership state and authenticated QUIC channels.
#![forbid(unsafe_code)]

pub mod audio;
pub mod capabilities;
pub mod clipboard_sync;
pub mod drag_feedback;
pub mod exchange;
pub mod media;
pub mod pairing;
pub mod passkey;
pub mod protocol;
pub mod state;
pub mod transport;
pub mod uac;

pub use capabilities::{PeerCapabilities, PeerOs};
pub use pairing::{
    AuthorizedClient, ImportedCredential, IssuedPairingCode, PAIRING_ALPN, PAIRING_BUNDLE_FORMAT,
    PairedRemote, PairingBundle, ParsedPairingUri, ServerTrust, format_pairing_uri,
    normalize_pairing_code, pair_online, parse_pairing_uri, sanitize_device_name,
};
pub use protocol::*;
pub use state::SessionState;
pub use transport::{
    AudioSender, Identity, Link, MediaPacket, MediaReceiver, MediaSender, Server,
    VideoStreamAckReader, VideoStreamAckWriter, VideoStreamFrameReader, VideoStreamReceiver,
    VideoStreamSender, VideoStreamWriter, connect, format_connection_stats, generate_identity_pair,
    read_message, write_message,
};
