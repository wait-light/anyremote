//! Structured host-side platform errors preserving native diagnostic chains.

use std::fmt;

/// Boxed thread-safe error preserving native OS diagnostics (`HRESULT`, `OSStatus`, `errno`).
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Structured error returned by host OS adapters so host orchestration can
/// distinguish source retirement, topology changes, device loss, and permission gaps.
#[derive(Debug)]
pub enum HostError {
    /// GPU device reset or adapter change; rebuild capture and encoder devices.
    DeviceLost(BoxError),
    /// The captured window or display permanently closed.
    SourceClosed,
    /// Display topology changed and invalidated prior monitor identities or mappings.
    TopologyChanged(BoxError),
    /// Missing OS permission (e.g. macOS Screen Recording / Accessibility, Windows UIPI).
    PermissionDenied {
        capability: &'static str,
        source: Option<BoxError>,
    },
    /// Operation was explicitly cancelled or exceeded its caller-provided deadline.
    Cancelled,
    /// Current host platform or hardware does not support the requested capability.
    Unsupported(&'static str),
    /// Temporary contention; safe to retry.
    Transient(BoxError),
    /// Other native OS failure retaining its original diagnostic chain.
    Native(BoxError),
}

impl HostError {
    pub fn native(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Native(Box::new(err))
    }

    pub const fn is_source_closed(&self) -> bool {
        matches!(self, Self::SourceClosed)
    }

    pub const fn is_topology_changed(&self) -> bool {
        matches!(self, Self::TopologyChanged(_))
    }

    pub const fn is_device_lost(&self) -> bool {
        matches!(self, Self::DeviceLost(_))
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceLost(err) => write!(f, "host graphics device lost: {err}"),
            Self::SourceClosed => f.write_str("host capture source closed"),
            Self::TopologyChanged(err) => write!(f, "host display topology changed: {err}"),
            Self::PermissionDenied { capability, source } => match source {
                Some(err) => write!(f, "host permission denied for {capability}: {err}"),
                None => write!(f, "host permission denied for {capability}"),
            },
            Self::Cancelled => f.write_str("host operation cancelled"),
            Self::Unsupported(feature) => write!(f, "unsupported host capability: {feature}"),
            Self::Transient(err) => write!(f, "transient host error: {err}"),
            Self::Native(err) => write!(f, "native host error: {err}"),
        }
    }
}

impl std::error::Error for HostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DeviceLost(err)
            | Self::TopologyChanged(err)
            | Self::Transient(err)
            | Self::Native(err) => Some(err.as_ref()),
            Self::PermissionDenied { source, .. } => source.as_deref().map(|e| e as _),
            Self::SourceClosed | Self::Cancelled | Self::Unsupported(_) => None,
        }
    }
}
