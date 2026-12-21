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

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake compositor: geometry flips when an action is applied, and the
    /// matching layout event is delivered on the next reconcile.
    struct Harness {
        reconciler: Reconciler,
        windows: Vec<WindowState>,
        pending_layout: Vec<u64>,
        last_view: Vec<u64>,
    }

    impl Harness {
        fn new(tiling: bool, first_only: bool) -> Self {
            Self {
                reconciler: Reconciler::new(tiling, first_only, false),
                windows: Vec::new(),
                pending_layout: Vec::new(),
                last_view: Vec::new(),
            }
        }

        fn add(&mut self, id: u64, workspace: u64, maximized: bool) {
            self.windows.push(WindowState {
                id,
                workspace_id: Some(workspace),
                is_floating: false,
                maximized: Some(maximized),
                workspace_active: true,
                output: Some("DP-1".to_string()),
                output_size: Some((1920, 1080)),
                is_focused: false,
                column_pos: None,
            });
        }

        fn get(&mut self, id: u64) -> &mut WindowState {
            self.windows.iter_mut().find(|w| w.id == id).unwrap()
        }

        fn remove(&mut self, id: u64) {
            self.windows.retain(|w| w.id != id);
        }

        /// Reconcile, apply returned actions to fake geometry, and return
        /// the actions. Layout events for applied actions arrive on the
        /// next step, like the real event stream.
        fn step(&mut self) -> Vec<(u64, bool)> {
            self.step_initial(false)
        }

        fn step_initial(&mut self, initial: bool) -> Vec<(u64, bool)> {
            let layout = std::mem::take(&mut self.pending_layout);
            let (actions, view) =
                self.reconciler
                    .reconcile(&self.windows.clone(), &layout, false, initial);
            self.last_view = view;
            for &(id, desired) in &actions {
                self.reconciler.action_issued(id, desired);
                self.get(id).maximized = Some(desired);
                self.pending_layout.push(id);
            }
            actions
        }

        /// Deliver a layout event for a window whose geometry the test
        /// changed by hand, as a manual maximize or unmaximize would.
        fn place(&mut self, id: u64, column: usize, focused: bool) {
            let window = self.get(id);
            window.column_pos = Some((column, 0));
            window.is_focused = focused;
        }

        fn manual_layout(&mut self, id: u64) {
            self.pending_layout.push(id);
        }
    }

    #[test]
    fn lone_window_maximizes_and_second_window_collapses_it_in_tiling_mode() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        assert_eq!(h.step(), vec![]);

        h.add(2, 10, false);
        assert_eq!(h.step(), vec![(1, false)]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn without_tiling_mode_second_window_leaves_first_maximized() {
        let mut h = Harness::new(false, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn closing_second_window_remaximizes_the_remaining_one() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.step();
        h.add(2, 10, false);
        h.step();
        h.step();
        h.remove(2);
        assert_eq!(h.step(), vec![(1, true)]);
    }

    #[test]
    fn manually_maximized_window_is_never_collapsed_by_tiling() {
        let mut h = Harness::new(true, false);
        // Window 1 was maximized by hand before Oniri ever acted.
        h.add(1, 10, true);
        assert_eq!(h.step_initial(true), vec![]);
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.step(), vec![]);
        // Company leaves and returns. Still manual, still untouched.
        h.remove(2);
        assert_eq!(h.step(), vec![]);
        h.add(3, 10, false);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn app_opening_alone_already_maximized_is_adopted_and_collapses() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        // Discord/Chrome/Signal restore maximized state on launch.
        h.add(1, 10, true);
        assert_eq!(h.step(), vec![]);
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![(1, false)]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn startup_singleton_maximized_before_oniri_stays_manual() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, true);
        assert_eq!(h.step_initial(true), vec![]);
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn two_apps_restoring_maximized_with_company_are_adopted_and_collapse() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        // Discord and Chrome both restore maximized state on launch.
        // Neither was maximized by hand during the session, so both
        // are adopted and tiling collapses both.
        h.add(1, 10, true);
        h.add(2, 10, true);
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn startup_pair_maximized_before_oniri_stays_manual() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, true);
        h.add(2, 10, true);
        assert_eq!(h.step_initial(true), vec![]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn manual_maximize_after_seen_unmaximized_is_not_adopted() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        assert_eq!(h.step_initial(true), vec![]);
        h.get(1).maximized = Some(true);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.get(1).maximized, Some(true));
    }

    #[test]
    fn manual_maximize_in_a_pair_survives_moves_and_settle() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        assert_eq!(h.step_initial(true), vec![]);
        // User maximizes window 2 by hand inside the pair.
        h.get(2).maximized = Some(true);
        h.manual_layout(2);
        assert_eq!(h.step(), vec![]);
        // Move it next to another window on a different workspace.
        // Window 3 alone maximizes, then collapses when window 2 joins.
        // Window 1 alone re-maximizes. Manual window 2 never toggles.
        h.add(3, 20, false);
        assert_eq!(h.step(), vec![(3, true)]);
        h.step();
        h.get(2).workspace_id = Some(20);
        assert_eq!(h.step(), vec![(1, true), (3, false)]);
        h.manual_layout(2);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.get(2).maximized, Some(true));
    }

    #[test]
    fn fullscreen_window_reads_as_manual_and_is_not_collapsed() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        assert_eq!(h.step_initial(true), vec![]);
        // Window 2 goes fullscreen by hand. Geometry matches the
        // output, the same as maximized.
        h.get(2).maximized = Some(true);
        h.manual_layout(2);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.get(2).maximized, Some(true));
    }

    #[test]
    fn manual_unmaximize_of_lone_window_is_not_fought() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        h.get(1).maximized = Some(false);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.step(), vec![]);
        // A second window comes and goes. The new lone epoch maximizes.
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![]);
        h.remove(2);
        assert_eq!(h.step(), vec![(1, true)]);
    }

    #[test]
    fn manual_remaximize_after_manual_unmaximize_stays_manual() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.step();
        h.step();
        h.get(1).maximized = Some(false);
        h.manual_layout(1);
        h.step();
        h.get(1).maximized = Some(true);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
        h.add(2, 10, false);
        // The user maximized it last, so tiling does not collapse it.
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn startup_singleton_already_maximized_is_left_alone() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, true);
        h.add(2, 20, false);
        assert_eq!(h.step_initial(true), vec![(2, true)]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn unknown_geometry_never_toggles() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.get(1).maximized = None;
        // Snapshot arrived before workspace/output data.
        assert_eq!(h.step_initial(true), vec![]);
        assert_eq!(h.step(), vec![]);
        // Geometry arrives and already reads maximized. No wrong toggle.
        h.get(1).maximized = Some(true);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn inactive_workspace_waits_until_activated_in_column_mode() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.get(1).workspace_active = false;
        assert_eq!(h.step_initial(true), vec![]);
        h.get(1).workspace_active = true;
        assert_eq!(h.step(), vec![(1, true)]);
    }

    #[test]
    fn edges_mode_acts_on_inactive_workspaces() {
        let mut r = Reconciler::new(true, false, true);
        let windows = vec![WindowState {
            id: 1,
            workspace_id: Some(10),
            is_floating: false,
            maximized: Some(false),
            workspace_active: false,
            output: Some("DP-1".to_string()),
            output_size: Some((1920, 1080)),
            is_focused: false,
            column_pos: None,
        }];
        assert_eq!(r.reconcile(&windows, &[], false, true).0, vec![(1, true)]);
    }

    #[test]
    fn edges_mode_toggles_only_when_geometry_disagrees() {
        // Edges mode toggles like upstream, so the geometry guard is
        // what prevents toggling an already-maximized window off.
        let window = |maximized| WindowState {
            id: 1,
            workspace_id: Some(10),
            is_floating: false,
            maximized,
            workspace_active: true,
            output: Some("DP-1".to_string()),
            output_size: Some((1920, 1080)),
            is_focused: false,
            column_pos: None,
        };
        let mut r = Reconciler::new(true, false, true);
        assert_eq!(
            r.reconcile(&[window(Some(true))], &[], false, true).0,
            vec![]
        );
        let mut r = Reconciler::new(true, false, true);
        assert_eq!(r.reconcile(&[window(None)], &[], false, true).0, vec![]);
        let mut r = Reconciler::new(true, false, true);
        assert_eq!(
            r.reconcile(&[window(Some(false))], &[], false, true).0,
            vec![(1, true)]
        );
    }

    #[test]
    fn first_only_maximizes_new_singletons_not_startup_or_remaining() {
        let mut h = Harness::new(true, true);
        h.add(1, 10, false);
        assert_eq!(h.step_initial(true), vec![]);
        // A window first seen alone after startup is eligible.
        h.add(2, 20, false);
        assert_eq!(h.step(), vec![(2, true)]);
        h.step();
        // Last remaining after a close is not maximized in first-only.
        h.add(3, 30, false);
        h.add(4, 30, false);
        assert_eq!(h.step(), vec![]);
        h.remove(4);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn move_between_workspaces_on_same_output_maximizes_immediately() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        h.step_initial(true);
        h.get(2).workspace_id = Some(20);
        assert_eq!(h.step(), vec![(1, true), (2, true)]);
    }

    #[test]
    fn move_to_occupied_workspace_collapses_oniri_and_adopted() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        h.add(2, 20, true); // opened alone already maximized, so adopted
        assert_eq!(h.step(), vec![]);
        h.get(1).workspace_id = Some(20);
        // Both collapse: window 1 Oniri maximized, window 2 adopted.
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
    }

    #[test]
    fn monitor_move_waits_for_layout_before_toggling() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        h.step_initial(true);
        // Window 2 moves alone to a workspace on another monitor. Its
        // tile size still describes the old output, so geometry reads
        // maximized against the smaller monitor. Toggling now would
        // unmaximize it.
        h.get(2).workspace_id = Some(20);
        h.get(2).output = Some("HDMI-1".to_string());
        h.get(2).output_size = Some((1366, 768));
        h.get(2).maximized = Some(true);
        assert_eq!(h.step(), vec![(1, true)]);
        // Layout lands with the true, unmaximized size.
        h.get(2).maximized = Some(false);
        h.manual_layout(2);
        assert_eq!(h.step(), vec![(2, true)]);
    }

    #[test]
    fn workspace_moved_to_another_output_waits_for_layout() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        // Whole workspace moves to a smaller monitor. Stale tile size
        // reads unmaximized against it until layout settles.
        h.get(1).output = Some("HDMI-1".to_string());
        h.get(1).output_size = Some((1366, 768));
        h.get(1).maximized = Some(false);
        assert_eq!(h.step(), vec![]);
        h.get(1).maximized = Some(true);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn output_disconnect_with_unknown_geometry_never_toggles() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.step();
        h.step();
        h.get(1).output = None;
        h.get(1).output_size = None;
        h.get(1).maximized = None;
        assert_eq!(h.step(), vec![]);
        // Workspace lands on the remaining monitor, still maximized.
        h.get(1).output = Some("HDMI-1".to_string());
        h.get(1).output_size = Some((1366, 768));
        h.get(1).maximized = Some(true);
        assert_eq!(h.step(), vec![]);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn in_flight_toggle_is_not_reissued_on_unrelated_events() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        // Issue the toggle but keep stale geometry, as the real stream
        // does until the layout event arrives.
        let actions = h
            .reconciler
            .reconcile(&h.windows.clone(), &[], false, false)
            .0;
        assert_eq!(actions, vec![(1, true)]);
        h.reconciler.action_issued(1, true);
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[], false, false)
                .0,
            vec![]
        );
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[99], false, false)
                .0,
            vec![]
        );
        // Layout event lands. Geometry now agrees, nothing to do.
        h.get(1).maximized = Some(true);
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[1], false, false)
                .0,
            vec![]
        );
    }

    #[test]
    fn failed_action_retries_on_focus_change_not_every_event() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        let actions = h
            .reconciler
            .reconcile(&h.windows.clone(), &[], false, false)
            .0;
        assert_eq!(actions, vec![(1, true)]);
        // Main records failure without recording issuance.
        h.reconciler.action_failed(1, true);
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[], false, false)
                .0,
            vec![]
        );
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[], true, false)
                .0,
            vec![(1, true)]
        );
    }

    #[test]
    fn window_closing_mid_flight_leaves_no_stale_state() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 20, false);
        assert_eq!(h.step(), vec![(1, true), (2, true)]);
        // Window 1 closes before its layout event. No action targets
        // it from stale bookkeeping. Window 2 was maximized by Oniri,
        // so it collapses next to company. Window 3 first appears
        // maximized, so it is adopted and collapses too.
        h.remove(1);
        h.add(3, 20, true);
        assert_eq!(h.step(), vec![(2, false), (3, false)]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn floating_window_is_ignored_and_remaining_window_maximizes() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        h.step_initial(true);
        h.get(2).is_floating = true;
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        // Tiling again counts as company and collapses window 1.
        h.get(2).is_floating = false;
        h.get(2).maximized = Some(false);
        assert_eq!(h.step(), vec![(1, false)]);
    }

    #[test]
    fn column_reorder_collapses_the_window_oniri_maximized() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.step();
        h.step();
        // User reorders columns, then a second window opens. Membership
        // order in the snapshot no longer puts window 1 first.
        h.windows.clear();
        h.add(2, 10, false);
        h.add(1, 10, true);
        assert_eq!(h.step(), vec![(1, false)]);
    }

    #[test]
    fn two_monitors_reconcile_independently() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 20, false);
        h.get(2).output = Some("HDMI-1".to_string());
        assert_eq!(h.step_initial(true), vec![(1, true), (2, true)]);
        h.step();
        h.add(3, 20, false);
        h.get(3).output = Some("HDMI-1".to_string());
        assert_eq!(h.step(), vec![(2, false)]);
        assert_eq!(h.get(1).maximized, Some(true));
    }

    #[test]
    fn swap_windows_between_workspaces_keeps_both_maximized() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 20, false);
        h.step_initial(true);
        h.step();
        h.get(1).workspace_id = Some(20);
        h.get(2).workspace_id = Some(10);
        assert_eq!(h.step(), vec![]);
        h.manual_layout(1);
        h.manual_layout(2);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn in_flight_entry_heals_when_geometry_arrives_without_layout_event() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        let actions = h
            .reconciler
            .reconcile(&h.windows.clone(), &[], false, false)
            .0;
        assert_eq!(actions, vec![(1, true)]);
        h.reconciler.action_issued(1, true);
        // Geometry reaches the desired state through another event and
        // no layout event ever comes. The window must not wedge: a
        // later manual unmaximize is observed and not fought.
        h.get(1).maximized = Some(true);
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[], false, false)
                .0,
            vec![]
        );
        h.get(1).maximized = Some(false);
        assert_eq!(
            h.reconciler
                .reconcile(&h.windows.clone(), &[1], false, false)
                .0,
            vec![]
        );
    }

    #[test]
    fn first_only_eligibility_is_consumed_by_company() {
        let mut h = Harness::new(true, true);
        h.add(1, 10, false);
        h.step_initial(true);
        h.add(2, 20, false);
        assert_eq!(h.step(), vec![(2, true)]);
        h.step();
        h.add(3, 20, false);
        assert_eq!(h.step(), vec![(2, false)]);
        h.step();
        h.remove(3);
        // Last remaining again, but first-only does not re-maximize.
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn manual_unmaximize_of_manually_maximized_lone_window_is_not_fought() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, true);
        assert_eq!(h.step_initial(true), vec![]);
        h.get(1).maximized = Some(false);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn window_that_never_reaches_output_size_is_toggled_once_per_epoch() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        // Toggle issued, but geometry never reaches maximized, as with
        // a max-size cap or a bar wider than the tolerance.
        let actions = h
            .reconciler
            .reconcile(&h.windows.clone(), &[], false, false)
            .0;
        assert_eq!(actions, vec![(1, true)]);
        h.reconciler.action_issued(1, true);
        for _ in 0..4 {
            assert_eq!(
                h.reconciler
                    .reconcile(&h.windows.clone(), &[1], false, false)
                    .0,
                vec![]
            );
        }
        // Company flips the desired state and ends the epoch. The
        // window was recorded as Oniri-maximized, geometry reads
        // unmaximized, so no collapse toggle is needed.
        h.add(2, 10, false);
        assert_eq!(h.step(), vec![]);
        h.remove(2);
        assert_eq!(h.step(), vec![(1, true)]);
    }

    #[test]
    fn same_size_monitor_move_maximizes_without_layout_event() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.add(2, 10, false);
        h.step_initial(true);
        h.get(2).workspace_id = Some(20);
        h.get(2).output = Some("HDMI-1".to_string());
        // Same output size, so geometry carries over and no layout
        // event is needed.
        assert_eq!(h.step(), vec![(1, true), (2, true)]);
    }

    #[test]
    fn float_and_unfloat_preserves_manual_state_and_ownership() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        h.get(1).maximized = Some(false);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
        h.get(1).is_floating = true;
        assert_eq!(h.step(), vec![]);
        h.get(1).is_floating = false;
        // Manual unmaximize survives the float epoch.
        assert_eq!(h.step(), vec![]);

        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        assert_eq!(h.step(), vec![(1, true)]);
        h.step();
        h.get(1).is_floating = true;
        assert_eq!(h.step(), vec![]);
        h.get(1).is_floating = false;
        assert_eq!(h.step(), vec![]);
        h.add(2, 10, false);
        // Ownership survives, so tiling still collapses window 1.
        assert_eq!(h.step(), vec![(1, false)]);
    }

    #[test]
    fn disconnect_then_smaller_output_waits_for_layout() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.step();
        h.step();
        h.get(1).output = None;
        h.get(1).output_size = None;
        h.get(1).maximized = None;
        assert_eq!(h.step(), vec![]);
        // Lands on a smaller monitor with stale geometry reading
        // unmaximized. The guard arms from the last known size, so
        // no toggle fires before layout settles.
        h.get(1).output = Some("HDMI-1".to_string());
        h.get(1).output_size = Some((1366, 768));
        h.get(1).maximized = Some(false);
        assert_eq!(h.step(), vec![]);
        h.get(1).maximized = Some(true);
        h.manual_layout(1);
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn first_only_window_moved_alone_is_not_eligible() {
        let mut h = Harness::new(true, true);
        h.add(1, 10, false);
        h.add(2, 10, false);
        assert_eq!(h.step_initial(true), vec![]);
        h.get(2).workspace_id = Some(20);
        // First-only acts on windows first opened alone, not on
        // windows moved alone.
        assert_eq!(h.step(), vec![]);
    }

    #[test]
    fn collapse_view_restore_waits_for_geometry_to_land() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        // Chrome + Chrome: both restore maximized, second one focused.
        // Unmaximizing restores column widths but niri keeps the view
        // scrolled to the right column, so the left column sits off
        // screen. Focus leftmost, then put focus back. The restore
        // must wait until reported geometry actually flips to tiling:
        // focusing while both columns are still full width leaves the
        // view where it was.
        h.add(1, 10, true);
        h.add(2, 10, true);
        h.place(1, 0, false);
        h.place(2, 1, true);
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
        assert_eq!(h.last_view, Vec::<u64>::new());
        // Stale geometry rounds, as in the live log: toggles sent but
        // both windows still report maximized. No focus actions yet.
        h.get(1).maximized = Some(true);
        h.get(2).maximized = Some(true);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
        // Geometry lands. Restore fires exactly once.
        h.get(1).maximized = Some(false);
        h.get(2).maximized = Some(false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, vec![1, 2]);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn pending_view_restore_expires_if_geometry_never_lands() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        h.add(1, 10, true);
        h.add(2, 10, true);
        h.place(1, 0, false);
        h.place(2, 1, true);
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
        // Geometry never flips. The pending restore expires instead
        // of firing much later against a view the user has settled.
        h.get(1).maximized = Some(true);
        h.get(2).maximized = Some(true);
        for _ in 0..25 {
            assert_eq!(h.step(), vec![]);
            assert_eq!(h.last_view, Vec::<u64>::new());
        }
        h.get(1).maximized = Some(false);
        h.get(2).maximized = Some(false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn manual_focus_change_cancels_pending_view_restore() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        h.add(1, 10, true);
        h.add(2, 10, true);
        h.place(1, 0, false);
        h.place(2, 1, true);
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
        // The user moves focus by hand before geometry lands. Do not
        // fight them with a restore afterwards.
        h.get(1).maximized = Some(true);
        h.get(2).maximized = Some(true);
        h.place(1, 0, true);
        h.place(2, 1, false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
        h.place(1, 0, false);
        h.place(2, 1, true);
        h.get(1).maximized = Some(false);
        h.get(2).maximized = Some(false);
        assert_eq!(h.step(), vec![]);
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn collapse_with_focused_leftmost_needs_no_view_fix() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        h.add(1, 10, true);
        h.add(2, 10, true);
        h.place(1, 0, true);
        h.place(2, 1, false);
        assert_eq!(h.step(), vec![(1, false), (2, false)]);
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn collapse_on_unfocused_workspace_never_steals_focus() {
        let mut h = Harness::new(true, false);
        h.step_initial(true);
        h.add(1, 10, true);
        h.add(2, 10, true);
        h.place(1, 0, false);
        h.place(2, 1, false);
        // Focus is on another workspace entirely.
        h.add(3, 20, false);
        h.place(3, 0, true);
        h.step();
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn maximize_batch_never_scrolls_the_view() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, false);
        h.place(1, 0, true);
        assert_eq!(h.step(), vec![(1, true)]);
        assert_eq!(h.last_view, Vec::<u64>::new());
    }

    #[test]
    fn repeated_reconcile_is_idempotent() {
        let mut h = Harness::new(true, false);
        h.add(1, 10, true);
        h.add(2, 10, false);
        for _ in 0..3 {
            assert_eq!(h.step_initial(true), vec![]);
        }
    }
}
