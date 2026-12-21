//! Oniri - A tool that automatically maximizes the only window of a niri workspace.
//!
//! It relies on the niri IPC to verify if a window is the only one of a workspace,
//! whether it's the first one opened or the last remaining ones after all the other windows got closed,
//! and maximize it if so.

use clap::{CommandFactory, Parser};
use log::{error, info};
use niri_ipc::{Event, state::EventStreamState, state::EventStreamStatePart};
use std::process;

mod args;
mod lockfile;
mod outputs_map; // https://github.com/Antiz96/oniri/issues/3
mod reclaim_space;
mod size_compare; // https://github.com/Antiz96/oniri/issues/3
mod socket_connections;
mod window;
mod window_snapshot;

fn main() {
    // Parse arguments
    let args = args::Args::parse();

    // Generate shell completions if the `completion` subcommand is passed
    if let Some(args::Commands::Completion { shell }) = args.command {
        args::print_completions(shell, &mut args::Args::command());
        return;
    }

    // Generate the man page if the `manual` subcommand is passed
    if let Some(args::Commands::Manual) = args.command {
        args::print_manual().unwrap_or_else(|error| {
            eprintln!("Error: {error:?}");
            process::exit(99);
        });
        return;
    }

    // Initialize logger
    env_logger::init();

    // Create (if needed) and acquire lockfile
    // Exit if there's already an instance running
    // or if there was an issue creating or acquiring the lockfile (e.g. permission issue)
    let _lockfile = lockfile::acquire_lockfile().unwrap_or_else(|error| {
        error!("{error:?}");
        process::exit(3);
    });

    // Run in "first-only" mode if the -F / --first-only arg is passed
    let first_only = args.first_only;
    if first_only {
        info!("Running in first-only mode: only acting on the first window");
    }

    // Run in "tiling-layout" mode if the -T / --tiling-layout arg is passed
    let tiling_layout = args.tiling_layout;
    if tiling_layout {
        info!(
            "Running in tiling-layout mode: Opening a second window will collapse the first window"
        );
    }

    // Run in "edges-maximizing" mode if the -E / --edges-maximizing arg is passed
    let edges_maximizing = args.edges_maximizing;
    if edges_maximizing {
        info!("Running in edges-maximizing mode: Maximize windows to edges");
    }

    // Run in "reclaim-space" mode if the -R / --reclaim-space arg is passed
    let reclaim_space = args.reclaim_space;
    if reclaim_space {
        info!("Running in reclaim-space mode: Reclaim empty screen space left by closed windows");
    }

    // Set pixel tolerances for window/output size comparison
    // This can be dropped once https://github.com/Antiz96/oniri/issues/3 is resolved
    let tol_h = args.height_tolerance;
    let tol_w = args.width_tolerance;
    info!("Using tolerances: height={tol_h}, width={tol_w}");

    // Initialize connections to niri IPC socket, start the event stream and gather events
    let (event_socket, mut action_socket) = socket_connections::init_socket_connections()
        .unwrap_or_else(|error| {
            error!("{error:?}");
            process::exit(4);
        });

    // Gather state and create an outputs map
    // This can be dropped once https://github.com/Antiz96/oniri/issues/3 is resolved
    let mut state = EventStreamState::default();
    let mut outputs = outputs_map::init_outputs_map(&mut action_socket).unwrap_or_else(|error| {
        error!("{error:?}");
        process::exit(7);
    });

    // Edges toggles need no focus change, so they may act on inactive
    // workspaces. Column mode waits for the workspace to be active.
    let mut reconciler =
        window_snapshot::Reconciler::new(tiling_layout, first_only, edges_maximizing);
    let mut initial_snapshot = true;

    // Read events gathered from the IPC socket
    let mut read_event = event_socket.read_events();

    // Loop over events. Every event reconciles desired state against
    // current membership, so a missed or reordered event heals on the
    // next one instead of leaving a window stuck.
    while let Ok(event) = read_event().inspect_err(|error| {
        error!("Failed to read Niri IPC event: {error:?}");
        process::exit(6);
    }) {
        // Capture the closed window's workspace before applying, so
        // reclaim-space gates on that workspace, not the focused one.
        let closed_workspace = match &event {
            Event::WindowClosed { id } => state
                .windows
                .windows
                .get(id)
                .and_then(|window| window.workspace_id),
            _ => None,
        };
        state.apply(event.clone());

        let mut layout_changed = Vec::new();
        if let Event::WindowLayoutsChanged { changes } = &event {
            layout_changed = changes.iter().map(|(id, _)| *id).collect();
        }
        let mut focus_changed = false;
        match &event {
            // niri has no outputs-changed event. Refresh on workspace
            // changes and layout changes, since a resolution or scale
            // change can surface as either.
            Event::WorkspacesChanged { .. } | Event::WindowLayoutsChanged { .. } => {
                match outputs_map::refresh_outputs_map(&mut action_socket) {
                    Ok(updated) => outputs = updated,
                    Err(error) => error!("Failed to refresh Niri outputs: {error:?}"),
                }
            }
            Event::WindowFocusChanged { .. } => {
                focus_changed = true;
            }
            Event::WindowClosed { .. } if reclaim_space => {
                if let Some(workspace_id) = closed_workspace {
                    reclaim_closed_space(&state, workspace_id, &mut action_socket);
                }
            }
            _ => {}
        }

        let windows = state
            .windows
            .windows
            .values()
            .map(|window| {
                let workspace = window
                    .workspace_id
                    .and_then(|ws_id| state.workspaces.workspaces.get(&ws_id));
                window_snapshot::WindowState {
                    id: window.id,
                    workspace_id: window.workspace_id,
                    is_floating: window.is_floating,
                    maximized: size_compare::is_maximized(
                        &state, &outputs, window.id, tol_w, tol_h,
                    ),
                    workspace_active: workspace.is_some_and(|ws| ws.is_active),
                    output: workspace.and_then(|ws| ws.output.clone()),
                    is_focused: window.is_focused,
                    column_pos: window.layout.pos_in_scrolling_layout,
                    output_size: workspace
                        .and_then(|ws| ws.output.as_ref())
                        .and_then(|name| outputs.get(name))
                        .and_then(|output| output.logical.as_ref())
                        .map(|logical| (logical.width as i32, logical.height as i32)),
                }
            })
            .collect::<Vec<_>>();

        let (actions, view_focus) =
            reconciler.reconcile(&windows, &layout_changed, focus_changed, initial_snapshot);
        if matches!(event, Event::WindowsChanged { .. }) {
            initial_snapshot = false;
        }

        for (window_id, desired_maximized) in actions {
            match window::set_window_maximized(
                &mut action_socket,
                &state,
                window_id,
                edges_maximizing,
            ) {
                Ok(()) => reconciler.action_issued(window_id, desired_maximized),
                Err(error) => {
                    error!("{error:?}");
                    reconciler.action_failed(window_id, desired_maximized);
                }
            }
        }

        // Once a collapse batch's geometry has landed, niri still
        // keeps the view scrolled to the column that was maximized,
        // leaving left columns off screen. The reconciler defers
        // these focus actions until the tiling geometry reports in:
        // focus the leftmost window, then restore the original focus.
        for window_id in view_focus {
            if let Err(error) = window::focus_window(&mut action_socket, window_id) {
                error!("{error:?}");
            }
        }
    }
}

/// In reclaim-space mode, nudge focus after a close leaves a gap at the
/// edge of the viewport. Only when the workspace still has company: a
/// lone remaining window is maximized by reconciliation instead.
fn reclaim_closed_space(
    state: &EventStreamState,
    closed_workspace: u64,
    action_socket: &mut niri_ipc::socket::Socket,
) {
    let Some(focused) = state.windows.windows.values().find(|w| w.is_focused) else {
        return;
    };
    if focused.workspace_id != Some(closed_workspace) {
        return;
    }
    let remaining = state
        .windows
        .windows
        .values()
        .filter(|w| w.workspace_id == Some(closed_workspace) && !w.is_floating)
        .count();
    if remaining > 1 && reclaim_space::is_last(state, focused.id) {
        reclaim_space::nudge_focus(action_socket).unwrap_or_else(|error| {
            error!("{error:?}");
        });
    }
}
