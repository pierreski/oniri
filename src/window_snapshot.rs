//! Desired-state reconciliation for workspace membership.
//!
//! Every IPC event rebuilds the window list and this module decides which
//! maximize toggles, if any, move reality toward the desired state: a lone
//! tiled window is maximized, and in tiling-layout mode a window Oniri
//! maximized is unmaximized once it has company. There is no pending-move
//! queue to go stale. A toggle is only issued when geometry disagrees with
//! the desired state, at most once per desired-state epoch, so a window
//! that can never reach output size is not toggled in a loop.
//!
//! Manual maximize state is sticky. Tiling mode only unmaximizes windows
//! in `oniri_maximized`, so a window the user maximized by hand is never
//! collapsed. A window first seen after startup already maximized is
//! adopted into `oniri_maximized`, alone or next to company: apps that
//! restore maximized state on launch would otherwise stay maximized
//! next to company forever. A manual unmaximize of a lone window is
//! remembered until the workspace gains company, so Oniri does not
//! fight the user. After a collapse batch in the focused workspace,
//! once the unmaximize geometry has landed, focus visits the
//! leftmost window and returns, so niri scrolls left columns back on
//! screen instead of leaving the view offset at the formerly
//! maximized column. One limit: fullscreen reads the same as
//! maximized in geometry, so a window fullscreened after Oniri
//! maximized it still collapses when
//! company arrives. The IPC has no fullscreen field to tell them apart.
use std::collections::{HashMap, HashSet};

/// One window as seen in the current event-stream snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub id: u64,
    pub workspace_id: Option<u64>,
    pub is_floating: bool,
    /// Geometry verdict: `None` when the workspace or output is not known
    /// yet, in which case no toggle may be issued for this window.
    pub maximized: Option<bool>,
    /// Whether the window's workspace is the active one on its output.
    pub workspace_active: bool,
    /// Output name of the window's workspace, when known.
    pub output: Option<String>,
    /// Logical size of that output, when known. A size change means
    /// geometry was measured against a different monitor and is stale
    /// until the window's next layout event. Same-size monitor moves
    /// need no guard: the geometry verdict carries over.
    pub output_size: Option<(i32, i32)>,
    /// Whether this window holds keyboard focus.
    pub is_focused: bool,
    /// (column, row) in the scrolling layout, when known.
    pub column_pos: Option<(usize, usize)>,
}

/// A toggle in flight or a monitor move waiting for fresh geometry.
#[derive(Debug, Clone, Copy)]
struct Awaiting {
    /// State the toggle was heading for. `None` is a monitor move.
    desired: Option<bool>,
    /// Reconciles since a monitor-move guard was armed. The guard
    /// expires after a few events so a layout event that arrived
    /// before the guard, or never arrives, cannot wedge the window.
    age: u32,
    /// The toggle failed to send. Retried when focus changes, since
    /// the common failure is no focused window to restore.
    failed: bool,
}

/// A view restore waiting for collapse geometry to land. Focusing
/// full-width columns does not move the view to where tiling needs
/// it, so the restore fires only once the collapsed windows report
/// unmaximized geometry.
struct PendingView {
    workspace: u64,
    /// Window holding focus when the collapse batch fired. Focus
    /// returns here after visiting the leftmost window.
    focused: u64,
    /// Windows the batch collapsed. The restore waits until each one
    /// still in the workspace reports unmaximized geometry.
    collapsed: Vec<u64>,
    /// Reconciles since arming. Expires so a restore never fires
    /// long after the user has settled the view themselves.
    age: u32,
}

fn leftmost(tiled: &[&WindowState], workspace: u64) -> Option<u64> {
    tiled
        .iter()
        .filter(|w| w.workspace_id == Some(workspace))
        .filter_map(|w| w.column_pos.map(|pos| (pos, w.id)))
        .min()
        .map(|(_, id)| id)
}

pub struct Reconciler {
    tiling_layout: bool,
    first_only: bool,
    /// Edges-mode toggles need no focus change, so they may act on
    /// inactive workspaces. Column mode must focus the window first, so
    /// it waits until the workspace is active on its output instead of
    /// shuffling what each monitor shows.
    act_on_inactive: bool,
    /// Windows Oniri itself maximized. Only these are ever unmaximized.
    oniri_maximized: HashSet<u64>,
    /// Lone windows the user unmaximized by hand. Cleared when the
    /// workspace gains company, so the next lone epoch maximizes again.
    manual_unmaximized: HashSet<u64>,
    /// Windows observed maximized while alone. If one later reads
    /// unmaximized while still alone, the user did that by hand. A
    /// remaining window after company leaves was never in this set, so
    /// it still maximizes. Cleared when company arrives.
    observed_maximized_alone: HashSet<u64>,
    awaiting_layout: HashMap<u64, Awaiting>,
    /// Windows seen in any earlier snapshot, for first-only eligibility.
    seen: HashSet<u64>,
    /// Windows first seen alone after startup. First-only mode maximizes
    /// only these, never a last remaining window or a startup singleton.
    first_singletons: HashSet<u64>,
    /// Last known output size each window was seen on. Never overwritten
    /// with `None`, so a disconnect cannot erase the monitor-move guard.
    last_output_size: HashMap<u64, (i32, i32)>,
    pending_view: Option<PendingView>,
}

impl Reconciler {
    pub fn new(tiling_layout: bool, first_only: bool, act_on_inactive: bool) -> Self {
        Self {
            tiling_layout,
            first_only,
            act_on_inactive,
            oniri_maximized: HashSet::new(),
            manual_unmaximized: HashSet::new(),
            observed_maximized_alone: HashSet::new(),
            awaiting_layout: HashMap::new(),
            seen: HashSet::new(),
            first_singletons: HashSet::new(),
            last_output_size: HashMap::new(),
            pending_view: None,
        }
    }

    /// Decide toggles for the current snapshot. `layout_changed` lists
    /// windows whose layout event just arrived. `focus_changed` retries
    /// toggles that failed to send. `initial` marks the first snapshot
    /// after startup. Returns `(window_id, desired_maximized)`.
    pub fn reconcile(
        &mut self,
        windows: &[WindowState],
        layout_changed: &[u64],
        focus_changed: bool,
        initial: bool,
    ) -> (Vec<(u64, bool)>, Vec<u64>) {
        let tiled: Vec<&WindowState> = windows
            .iter()
            .filter(|w| !w.is_floating && w.workspace_id.is_some())
            .collect();
        // Floating windows keep their bookkeeping. Only closed windows
        // are forgotten, so float and unfloat does not erase manual
        // state or ownership.
        let present: HashSet<u64> = windows.iter().map(|w| w.id).collect();
        self.oniri_maximized.retain(|id| present.contains(id));
        self.manual_unmaximized.retain(|id| present.contains(id));
        self.observed_maximized_alone
            .retain(|id| present.contains(id));
        self.awaiting_layout.retain(|id, _| present.contains(id));
        self.seen.retain(|id| present.contains(id));
        self.first_singletons.retain(|id| present.contains(id));
        self.last_output_size.retain(|id, _| present.contains(id));

        let mut counts = HashMap::<u64, usize>::new();
        for window in &tiled {
            *counts.entry(window.workspace_id.unwrap()).or_default() += 1;
        }
        let alone = |w: &WindowState| counts[&w.workspace_id.unwrap()] == 1;

        // Age monitor-move guards and expire stale ones.
        self.awaiting_layout.retain(|_, awaiting| {
            if awaiting.desired.is_none() {
                awaiting.age += 1;
                awaiting.age <= 3
            } else {
                true
            }
        });
        if focus_changed {
            self.awaiting_layout.retain(|_, awaiting| !awaiting.failed);
        }

        // A layout event completes a toggle in flight only when
        // geometry reached the desired state. If it still disagrees,
        // the entry stays and bounds the window to one attempt for
        // this desired-state epoch. Those windows skip manual-state
        // observation this round: the geometry change was ours.
        let mut completed = HashSet::new();
        for window in &tiled {
            let Some(awaiting) = self.awaiting_layout.get(&window.id) else {
                continue;
            };
            let layout_landed = layout_changed.contains(&window.id);
            let reached = awaiting.desired.is_some() && window.maximized == awaiting.desired;
            if reached || (layout_landed && awaiting.desired.is_none()) {
                self.awaiting_layout.remove(&window.id);
                completed.insert(window.id);
            }
        }

        for window in &tiled {
            // Monitor move to a different size: geometry still
            // describes the old output. Wait for the layout event.
            if let Some(size) = window.output_size {
                let previous = self.last_output_size.insert(window.id, size);
                if let Some(old) = previous
                    && old != size
                {
                    self.awaiting_layout.entry(window.id).or_insert(Awaiting {
                        desired: None,
                        age: 0,
                        failed: false,
                    });
                }
            }

            if !alone(window) {
                // Company ends the manual-unmaximize epoch, consumes
                // first-only eligibility, and resets the observed-alone
                // record so a remaining window maximizes later.
                self.manual_unmaximized.remove(&window.id);
                self.first_singletons.remove(&window.id);
                self.observed_maximized_alone.remove(&window.id);
            }

            if !self.seen.contains(&window.id) {
                if !initial {
                    if alone(window) {
                        self.first_singletons.insert(window.id);
                    }
                    // Apps that restore maximized state on launch open
                    // already maximized, alone or next to company.
                    // Oniri sees every window from startup, so a window
                    // first appearing maximized was maximized by the
                    // app or a window rule, never by hand during the
                    // session. Adopt that state as Oniri-managed so
                    // tiling collapses it. Windows in the initial
                    // snapshot may have been maximized by hand before
                    // Oniri started. Those stay manual.
                    if window.maximized == Some(true) {
                        self.oniri_maximized.insert(window.id);
                    }
                }
                self.seen.insert(window.id);
            }

            self.observe_manual_state(window, alone(window), &completed);
        }

        let mut actions = Vec::new();
        for window in &tiled {
            if !window.workspace_active && !self.act_on_inactive {
                continue;
            }
            let Some(maximized) = window.maximized else {
                continue;
            };
            let desired = if alone(window) {
                if self.manual_unmaximized.contains(&window.id)
                    || (self.first_only && !self.first_singletons.contains(&window.id))
                {
                    None
                } else {
                    Some(true)
                }
            } else if self.tiling_layout && self.oniri_maximized.contains(&window.id) {
                Some(false)
            } else {
                None
            };
            // One attempt per desired-state epoch. An awaiting entry
            // for the same desired state blocks reissue. A flipped
            // desired state clears it and acts on the new epoch.
            if let Some(awaiting) = self.awaiting_layout.get(&window.id) {
                if awaiting.desired.is_some() && awaiting.desired == desired {
                    continue;
                }
                if awaiting.desired.is_none() {
                    continue;
                }
                self.awaiting_layout.remove(&window.id);
            }
            if let Some(desired) = desired
                && maximized != desired
            {
                actions.push((window.id, desired));
            }
        }
        actions.sort_unstable();
        let view_focus = self.view_restore(windows, &tiled, &actions);
        (actions, view_focus)
    }

    /// Focus actions that undo the view scroll a collapse batch
    /// leaves behind. The maximized column was full width and
    /// focused, so the view is scrolled to it. Unmaximizing restores
    /// column widths but not the view offset, and left columns end
    /// up off screen. Focus the leftmost window so niri scrolls the
    /// view back, then restore the original focus. Only for the
    /// workspace holding focus, and only when a batch collapsed a
    /// window there. Ordinary events never scroll the view.
    ///
    /// The restore is deferred. Toggle actions are sent before niri
    /// applies the new geometry, and focusing columns that are still
    /// full width leaves the view where it was. A collapse batch arms
    /// a pending restore, and a later reconcile fires it once the
    /// collapsed windows report unmaximized geometry.
    fn view_restore(
        &mut self,
        windows: &[WindowState],
        tiled: &[&WindowState],
        actions: &[(u64, bool)],
    ) -> Vec<u64> {
        let collapsed: Vec<u64> = actions
            .iter()
            .filter(|&&(_, desired)| !desired)
            .map(|&(id, _)| id)
            .collect();
        if !collapsed.is_empty() {
            // A new collapse batch supersedes any pending restore.
            self.pending_view = None;
            let Some(focused) = tiled.iter().find(|w| w.is_focused) else {
                return Vec::new();
            };
            let workspace = focused.workspace_id.unwrap();
            let collapsed_here: Vec<u64> = collapsed
                .into_iter()
                .filter(|id| {
                    tiled
                        .iter()
                        .any(|w| w.id == *id && w.workspace_id == Some(workspace))
                })
                .collect();
            if collapsed_here.is_empty() {
                return Vec::new();
            }
            match leftmost(tiled, workspace) {
                Some(id) if id != focused.id => {
                    self.pending_view = Some(PendingView {
                        workspace,
                        focused: focused.id,
                        collapsed: collapsed_here,
                        age: 0,
                    });
                }
                _ => {}
            }
            return Vec::new();
        }

        let Some(mut pending) = self.pending_view.take() else {
            return Vec::new();
        };
        pending.age += 1;
        // Expire, or cancel when the user has taken over: the
        // originally focused window closed, left the workspace, or
        // focus moved by hand. Our own focus actions cannot cancel
        // the restore, since it is already spent when they fire.
        let focus_intact = windows
            .iter()
            .any(|w| w.is_focused && w.id == pending.focused)
            && tiled
                .iter()
                .any(|w| w.id == pending.focused && w.workspace_id == Some(pending.workspace));
        if pending.age > 20 || !focus_intact {
            return Vec::new();
        }
        // Wait until every collapsed window still in the workspace
        // reports tiling geometry. One that closed or moved away no
        // longer blocks the restore.
        let landed = pending.collapsed.iter().all(|id| {
            !tiled.iter().any(|w| {
                w.id == *id
                    && w.workspace_id == Some(pending.workspace)
                    && w.maximized != Some(false)
            })
        });
        if !landed {
            self.pending_view = Some(pending);
            return Vec::new();
        }
        match leftmost(tiled, pending.workspace) {
            Some(id) if id != pending.focused => vec![id, pending.focused],
            _ => Vec::new(),
        }
    }

    /// Record a toggle the caller successfully sent.
    pub fn action_issued(&mut self, window_id: u64, desired_maximized: bool) {
        self.awaiting_layout.insert(
            window_id,
            Awaiting {
                desired: Some(desired_maximized),
                age: 0,
                failed: false,
            },
        );
        if desired_maximized {
            self.oniri_maximized.insert(window_id);
            self.manual_unmaximized.remove(&window_id);
        } else {
            self.oniri_maximized.remove(&window_id);
        }
    }

    /// Record a toggle that failed to send. Ownership is unchanged,
    /// since the toggle never happened. The attempt still counts for
    /// this epoch and retries when focus changes.
    pub fn action_failed(&mut self, window_id: u64, desired_maximized: bool) {
        self.awaiting_layout.insert(
            window_id,
            Awaiting {
                desired: Some(desired_maximized),
                age: 0,
                failed: true,
            },
        );
    }

    /// Learn manual maximize changes from geometry transitions. Runs
    /// on any event, since the new layout can be visible before the
    /// layout event arrives. Windows with a toggle in flight or just
    /// completed are skipped: that geometry change was ours.
    fn observe_manual_state(
        &mut self,
        window: &WindowState,
        alone: bool,
        completed: &HashSet<u64>,
    ) {
        if self.awaiting_layout.contains_key(&window.id) || !alone {
            return;
        }
        if completed.contains(&window.id) {
            // Our toggle landed. Record the observed state, but do not
            // learn manual transitions from our own geometry change.
            if window.maximized == Some(true) {
                self.observed_maximized_alone.insert(window.id);
            }
            return;
        }
        match window.maximized {
            Some(true) => {
                self.observed_maximized_alone.insert(window.id);
                // The user re-maximized a window they had unmaximized.
                // It is manual state now, so tiling must not collapse
                // it: keep it out of `oniri_maximized`.
                self.manual_unmaximized.remove(&window.id);
            }
            // Was maximized while alone, now is not, and we did not do
            // it. The user unmaximized by hand. Remember it so the
            // lone window is not immediately re-maximized. An output
            // resize can produce the same reading. Suppressing until
            // company arrives is cheaper than fighting the user.
            Some(false) if self.observed_maximized_alone.remove(&window.id) => {
                self.oniri_maximized.remove(&window.id);
                self.manual_unmaximized.insert(window.id);
            }
            _ => {}
        }
    }
}
