//! macOS `LocalImeBridge` preparing remote UTF-16 editing context and AppKit
//! caret anchor coordinates for `NSTextInputClient`.

use crate::{
    geometry::{AppKitRectPt, surface_px_to_appkit_view_pt},
    window::MacSurfaceId,
};
use anyremote_client_core::platform::{DisplayScale, LocalImeBridge, SurfaceRectPx};
use std::collections::HashMap;

/// Per-surface IME context consumed by an AppKit `NSView` implementing `NSTextInputClient`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacImeContext {
    pub active: bool,
    pub caret_in_surface: Option<SurfaceRectPx>,
    pub cancelled_generation: u64,
}

/// macOS IME bridge implementing [`LocalImeBridge`] for [`MacSurfaceId`].
#[derive(Default)]
pub struct MacImeBridge {
    contexts: HashMap<MacSurfaceId, MacImeContext>,
}

impl MacImeBridge {
    pub fn context(&self, surface: MacSurfaceId) -> Option<MacImeContext> {
        self.contexts.get(&surface).copied()
    }

    /// Computes the AppKit view-local logical point rectangle for
    /// `NSTextInputClient::firstRectForCharacterRange:actualRange:`.
    pub fn caret_in_appkit_view_pt(
        &self,
        surface: MacSurfaceId,
        view_height_px: i32,
        scale: DisplayScale,
    ) -> Option<AppKitRectPt> {
        let ctx = self.contexts.get(&surface)?;
        if !ctx.active {
            return None;
        }
        let caret = ctx.caret_in_surface?;
        Some(surface_px_to_appkit_view_pt(caret, view_height_px, scale))
    }

    pub fn remove_surface(&mut self, surface: MacSurfaceId) {
        self.contexts.remove(&surface);
    }
}

impl LocalImeBridge<MacSurfaceId> for MacImeBridge {
    fn sync_remote_context(
        &mut self,
        surface: MacSurfaceId,
        active: bool,
        caret_in_surface: Option<SurfaceRectPx>,
    ) {
        let entry = self.contexts.entry(surface).or_insert(MacImeContext {
            active: false,
            caret_in_surface: None,
            cancelled_generation: 0,
        });
        entry.active = active;
        entry.caret_in_surface = if active { caret_in_surface } else { None };
    }

    fn cancel_composition(&mut self, surface: MacSurfaceId) {
        let entry = self.contexts.entry(surface).or_insert(MacImeContext {
            active: false,
            caret_in_surface: None,
            cancelled_generation: 0,
        });
        entry.active = false;
        entry.caret_in_surface = None;
        entry.cancelled_generation = entry.cancelled_generation.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_bridge_projects_caret_and_clears_context_on_cancel() {
        let mut bridge = MacImeBridge::default();
        let surface = MacSurfaceId::new(7);
        bridge.sync_remote_context(surface, true, Some(SurfaceRectPx::new(40, 60, 44, 92)));
        let rect = bridge
            .caret_in_appkit_view_pt(surface, 400, DisplayScale::new(2.0))
            .expect("active caret rect");
        assert_eq!(
            rect,
            AppKitRectPt {
                x: 20.0,
                y: 154.0,
                width: 2.0,
                height: 16.0,
            }
        );

        bridge.cancel_composition(surface);
        assert!(
            bridge
                .caret_in_appkit_view_pt(surface, 400, DisplayScale::new(2.0))
                .is_none()
        );
        assert_eq!(bridge.context(surface).unwrap().cancelled_generation, 1);
    }
}
