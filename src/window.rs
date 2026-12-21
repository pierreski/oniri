//! Helpers for maximizing/unmaximizing a window.
use anyhow::Context;
use log::{info, warn};
use niri_ipc::state::EventStreamState;
use niri_ipc::{Action, Request, socket::Socket};

pub fn set_window_maximized(
    socket: &mut Socket,
    state: &EventStreamState,
    window_id: u64,
    edges_maximizing: bool,
) -> anyhow::Result<()> {
    if edges_maximizing {
        socket
            .send(Request::Action(Action::MaximizeWindowToEdges {
                id: Some(window_id),
            }))
            .context("Failed to send maximize-to-edges toggle")?
            .map_err(anyhow::Error::msg)
            .context("Failed to toggle window maximize-to-edges")?;
        info!("Toggled maximize-to-edges for window {window_id}");
    } else {
        // MaximizeColumn acts on the focused window, so focus the target,
        // toggle, and put focus back.
        let Some(focused_id) = state
            .windows
            .windows
            .values()
            .find_map(|window| window.is_focused.then_some(window.id))
            .or_else(|| {
                state
                    .workspaces
                    .workspaces
                    .values()
                    .find(|workspace| workspace.is_focused)
                    .and_then(|workspace| workspace.active_window_id)
            })
        else {
            // Report failure so the caller retries on a later event
            // instead of recording a toggle that never happened.
            return Err(anyhow::anyhow!(
                "No focused window to restore after maximizing window {window_id}"
            ));
        };

        socket
            .send(Request::Action(Action::FocusWindow { id: window_id }))
            .context("Failed to send focus-window action")?
            .map_err(anyhow::Error::msg)
            .context("Failed to focus window")?;
        let toggle = socket
            .send(Request::Action(Action::MaximizeColumn {}))
            .context("Failed to send maximize-column action")
            .and_then(|response| {
                response
                    .map_err(anyhow::Error::msg)
                    .context("Failed to maximize column")
            });
        // Restore focus even when the toggle failed.
        let restore = socket
            .send(Request::Action(Action::FocusWindow { id: focused_id }))
            .context("Failed to send focus-window restoration action")
            .and_then(|response| {
                response
                    .map_err(anyhow::Error::msg)
                    .context("Niri failed to restore focused window")
            });
        toggle?;
        // The toggle happened even if focus restore failed. Report
        // success so ownership bookkeeping matches reality.
        if let Err(error) = restore {
            warn!("{error:?}");
        }
        info!("Toggled maximize-column for window {window_id}");
    }
    Ok(())
}

pub fn focus_window(socket: &mut Socket, window_id: u64) -> anyhow::Result<()> {
    socket
        .send(Request::Action(Action::FocusWindow { id: window_id }))
        .context("Failed to send focus-window action")?
        .map_err(anyhow::Error::msg)
        .context("Failed to focus window")?;
    info!("Focused window {window_id} to restore scrolling view");
    Ok(())
}
