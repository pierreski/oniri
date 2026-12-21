//! Hack to determine if a window is supposedly already maximized or not
//! based on a comparison between the window size and the output size.
//! This is to workaround the lack of a window "maximized" state to gather from the IPC,
//! and/or the lack of a way to set/unset the maximize state (rather than just toggling it).
//! This can be dropped once https://github.com/Antiz96/oniri/issues/3 is resolved.

use log::debug;
use niri_ipc::{Output, state::EventStreamState};
use std::collections::HashMap;

/// `None` means geometry cannot be judged yet (workspace or output not
/// known). Callers must not toggle on `None`: guessing "not maximized"
/// is how already-maximized windows got toggled off at startup.
pub fn is_maximized(
    state: &EventStreamState,
    outputs: &HashMap<String, Output>,
    window_id: u64,
    tol_w: i32,
    tol_h: i32,
) -> Option<bool> {
    let Some(window) = state.windows.windows.get(&window_id) else {
        debug!("Window {window_id} not found in state");
        return None;
    };

    if window.is_floating {
        debug!("Window {window_id} is floating, skipping");
        return None;
    }

    let Some(workspace) = window
        .workspace_id
        .and_then(|ws_id| state.workspaces.workspaces.get(&ws_id))
    else {
        debug!("Workspace for window {window_id} not found");
        return None;
    };

    let Some(logical) = workspace
        .output
        .as_ref()
        .and_then(|name| outputs.get(name))
        .and_then(|output| output.logical.as_ref())
    else {
        debug!(
            "Output for workspace {} not found or has no logical size",
            workspace.id
        );
        return None;
    };

    let out_w = logical.width as i32;
    let out_h = logical.height as i32;
    let (tile_w, tile_h) = window.layout.tile_size;
    let tile_w = tile_w as i32;
    let tile_h = tile_h as i32;
    let maximized = matches_output_size((tile_w, tile_h), (out_w, out_h), tol_w, tol_h);

    debug!(
        "Window {window_id}: out_w={out_w}, out_h={out_h}, tile_w={tile_w}, tile_h={tile_h}, tol_w={tol_w}, tol_h={tol_h}"
    );
    debug!("Window {window_id}: maximized={maximized}");
    Some(maximized)
}

fn matches_output_size(
    tile_size: (i32, i32),
    output_size: (i32, i32),
    tol_w: i32,
    tol_h: i32,
) -> bool {
    (output_size.0 - tile_size.0).abs() <= tol_w && (output_size.1 - tile_size.1).abs() <= tol_h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maximize_detection_uses_current_monitor_size() {
        let tile_size = (1920, 1080);
        assert!(matches_output_size(tile_size, (1920, 1080), 0, 0));
        assert!(!matches_output_size(tile_size, (2560, 1440), 0, 0));
        assert!(matches_output_size((2560, 1440), (2560, 1440), 0, 0));
    }

    #[test]
    fn maximize_detection_applies_width_and_height_tolerances_separately() {
        assert!(matches_output_size((1918, 1079), (1920, 1080), 2, 1));
        assert!(!matches_output_size((1917, 1079), (1920, 1080), 2, 1));
        assert!(!matches_output_size((1918, 1078), (1920, 1080), 2, 1));
    }
}
