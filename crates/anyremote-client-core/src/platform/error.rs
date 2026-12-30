//! Structured platform error classification preserving native error chains.

use std::fmt;

/// Boxed thread-safe error preserving native OS diagnostics (e.g. `HRESULT`, `OSStatus`, `errno`).
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Structured platform error returned by OS adapters.
///
/// Core orchestration branches on the variant to perform deterministic recovery
/// (such as rebuilding the graphics pipeline on `DeviceLost` or recreating a
/// single surface on `SurfaceLost`) without losing the original system error.
#[derive(Debug)]
pub enum PlatformError {
    /// GPU device reset or adapter switch; rebuild `GraphicsContext`, decoders, and presenters.
    DeviceLost(BoxError),
    /// Target window or swapchain became invalid; recreate only that surface's resources.
    SurfaceLost(BoxError),
    /// Missing OS permission (e.g. macOS Screen Recording / Accessibility, Windows UIPI).
    PermissionDenied {
        capability: &'static str,
        source: Option<BoxError>,
    },
    /// Operation was explicitly cancelled or exceeded its caller-provided deadline.
    Cancelled,
    /// Current platform or hardware does not support the requested mode or codec.
    Unsupported(&'static str),
    /// Temporary resource contention; safe to retry.
    Transient(BoxError),
    /// Other native OS failure retaining its original diagnostic chain.
    Native(BoxError),
}

impl PlatformError {
    /// Wraps any error as [`PlatformError::Native`].
    pub fn native(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Native(Box::new(err))
    }

    /// Wraps any error as [`PlatformError::DeviceLost`].
    pub fn device_lost(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::DeviceLost(Box::new(err))
    }

    /// Wraps any error as [`PlatformError::SurfaceLost`].
    pub fn surface_lost(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::SurfaceLost(Box::new(err))
    }

    /// Returns true if the error requires rebuilding the shared GPU device context.
    pub const fn is_device_lost(&self) -> bool {
        matches!(self, Self::DeviceLost(_))
    }

    /// Returns true if the error only invalidates a single surface or swapchain.
    pub const fn is_surface_lost(&self) -> bool {
        matches!(self, Self::SurfaceLost(_))
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceLost(err) => write!(f, "graphics device lost: {err}"),
            Self::SurfaceLost(err) => write!(f, "presentation surface lost: {err}"),
            Self::PermissionDenied { capability, source } => match source {
                Some(err) => write!(f, "permission denied for {capability}: {err}"),
                None => write!(f, "permission denied for {capability}"),
            },
            Self::Cancelled => f.write_str("platform operation cancelled"),
            Self::Unsupported(feature) => write!(f, "unsupported platform capability: {feature}"),
            Self::Transient(err) => write!(f, "transient platform error: {err}"),
            Self::Native(err) => write!(f, "native platform error: {err}"),
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DeviceLost(err)
            | Self::SurfaceLost(err)
            | Self::Transient(err)
            | Self::Native(err) => Some(err.as_ref()),
            Self::PermissionDenied { source, .. } => source.as_deref().map(|e| e as _),
            Self::Cancelled | Self::Unsupported(_) => None,
        }
    }
}
