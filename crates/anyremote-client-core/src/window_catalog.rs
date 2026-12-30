//! Native relationships are supplied by the host, never inferred from PID/title.
use anyremote_session::{WindowInfo, WindowRole};

/// Resolve a popup to its independent root. Missing/cyclic ownership remains
/// diagnostic-only until discovery supplies a confirmed relationship.
pub fn root(windows: &[WindowInfo], window: u64) -> Option<u64> {
    let mut current = windows.iter().find(|w| w.window_id == window)?;
    let app = current.app_id;
    for _ in 0..windows.len() {
        if current.app_id != app {
            return None;
        }
        if current.role == WindowRole::Independent {
            return Some(current.window_id);
        }
        let parent = current.parent_window_id?;
        current = windows.iter().find(|w| w.window_id == parent)?;
    }
    None
}

/// During a foreground transition the directory can briefly contain both
/// families or neither. Only an unambiguous live family can move local focus.
pub fn foreground_root(windows: &[WindowInfo]) -> Option<u64> {
    let mut family = None;
    for w in windows
        .iter()
        .filter(|w| w.foreground && w.visible && !w.minimized)
    {
        let id = root(windows, w.window_id)?;
        if family.is_some_and(|previous| previous != id) {
            return None;
        }
        family = Some(id);
    }
    family
}

pub fn rows(windows: &[WindowInfo]) -> Vec<(u64, String)> {
    let mut ordered: Vec<_> = windows
        .iter()
        .map(|window| {
            let mut path = vec![window.window_id];
            let mut current = window;
            while let Some(parent) = current.parent_window_id {
                if path.contains(&parent) {
                    break;
                }
                let Some(owner) = windows
                    .iter()
                    .find(|w| w.window_id == parent && w.app_id == window.app_id)
                else {
                    break;
                };
                path.push(parent);
                current = owner;
            }
            path.reverse();
            (window, path)
        })
        .collect();
    ordered.sort_by(|(left, a), (right, b)| (left.app_id, a).cmp(&(right.app_id, b)));
    ordered
        .into_iter()
        .map(|(window, path)| {
            let indent = "  ".repeat(path.len().saturating_sub(1));
            let label = format!(
                "{indent}app {} | {:?} parent={:?} | {}{}{}",
                window.app_id,
                window.role,
                window.parent_window_id,
                window.title,
                if window.enabled { "" } else { " [disabled]" },
                if window.foreground {
                    " [foreground]"
                } else {
                    ""
                }
            );
            (window.window_id, label)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::window;

    #[test]
    fn foreground_changes_must_resolve_to_one_live_window_family() {
        let mut root = window(true, 1);
        let mut other = root.clone();
        other.window_id = 25;
        let mut dialog = other.clone();
        dialog.window_id = 26;
        dialog.role = WindowRole::Owned;
        dialog.parent_window_id = Some(25);
        assert_eq!(
            foreground_root(&[root.clone(), other.clone(), dialog.clone()]),
            None
        );
        root.foreground = false;
        assert_eq!(
            foreground_root(&[root.clone(), other.clone(), dialog.clone()]),
            Some(25)
        );
        other.foreground = false;
        assert_eq!(
            foreground_root(&[root.clone(), other, dialog.clone()]),
            Some(25)
        );
        assert_eq!(foreground_root(&[root, dialog]), None);
    }

    #[test]
    fn owner_family_does_not_absorb_an_independent_window_in_the_same_app() {
        let first = window(true, 1);
        let mut popup = first.clone();
        popup.window_id = 30;
        popup.role = WindowRole::Owned;
        popup.parent_window_id = Some(20);
        let mut second = first.clone();
        second.window_id = 40;
        let windows = vec![second, popup, first];
        assert_eq!(root(&windows, 30), Some(20));
        assert_eq!(root(&windows, 40), Some(40));
        assert_eq!(
            rows(&windows).iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [20, 30, 40]
        );
    }

    #[test]
    fn unknown_cross_app_and_cyclic_parents_are_not_attachable() {
        let mut popup = window(false, 1);
        popup.role = WindowRole::Menu;
        popup.parent_window_id = Some(30);
        assert_eq!(root(&[popup.clone()], 20), None);
        let mut owner = window(false, 1);
        owner.window_id = 30;
        owner.app_id = 2;
        assert_eq!(root(&[popup.clone(), owner.clone()], 20), None);
        owner.app_id = 1;
        owner.role = WindowRole::Owned;
        owner.parent_window_id = Some(20);
        assert_eq!(root(&[popup, owner], 20), None);
    }
}
