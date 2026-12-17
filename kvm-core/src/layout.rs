use crate::EdgeMode;
use crate::InputEvent;
use serde::{Deserialize, Serialize};

/// Screen arrangement, like MWB's topology grid / Deskflow's layout editor.
///
/// Screen ids are LOCAL ONLY: each machine numbers itself 1 and its first
/// peer 2 (Swap sides only moves grid positions, never ids). Handoffs name
/// screens by device name across the wire — numbers must never decide
/// identity, because one side's numbering says nothing about the other's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub screens: Vec<Screen>,
    /// Which screen is "me" (the one this config lives on).
    pub self_screen: Option<ScreenId>,
    /// Spatial axis gates (multi-node grid): horizontal crossings
    /// (Left/Right) and vertical crossings (Top/Bottom) can each be
    /// turned off independently. Both default ON so existing layouts
    /// keep crossing exactly as they did before the toggles existed.
    #[serde(default = "default_true_axis")]
    pub horizontal_edges: bool,
    #[serde(default = "default_true_axis")]
    pub vertical_edges: bool,
    /// Wrap-around on the OUTER edges of a 3+-screen arrangement:
    /// pushing off the far right of a row re-enters that row's first
    /// screen from its left (and likewise on every outer edge,
    /// including Top/Bottom columns). OFF = bare clamp at outer edges.
    #[serde(default = "default_true_axis")]
    pub wrap_edges: bool,
}

fn default_true_axis() -> bool {
    true
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            screens: Vec::new(),
            self_screen: None,
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScreenId(pub u32);

/// Screen-id convention for a fresh pairing: self is always 1, first peer
/// is always 2, on EVERY machine. Positions (left/right) are per-machine
/// user arrangement and carry no identity.
pub const SELF_SCREEN_ID: ScreenId = ScreenId(1);
pub const FIRST_PEER_SCREEN_ID: ScreenId = ScreenId(2);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    pub id: ScreenId,
    pub name: String,
    /// Grid position in units of screens (0,0 top-left).
    pub x: i32,
    pub y: i32,
    /// Logical width used by the edge router. Physical pixel density remains
    /// a platform concern; this is the coordinate span used for handoff.
    #[serde(default = "default_screen_width")]
    pub width: u32,
    #[serde(default = "default_screen_height")]
    pub height: u32,
    /// Fingerprint of the paired peer occupying this screen. The local
    /// screen has no peer fingerprint.
    #[serde(default)]
    pub peer_fingerprint: Option<String>,
}

/// One physical monitor's rectangle in signed virtual-screen coords
/// (multi-monitor recognition, phase 0/1). Pure geometry used to map
/// OS cursor truth to the monitor it sits on; routing adopts these
/// per-monitor in a later phase. Legacy single-screen setups have one
/// rect at the origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorRect {
    pub fn contains(&self, vx: i32, vy: i32) -> bool {
        vx >= self.origin_x
            && vy >= self.origin_y
            && vx < self.origin_x + self.width as i32
            && vy < self.origin_y + self.height as i32
    }

    /// Virtual point -> monitor-local pixel (None outside).
    pub fn local_point(&self, vx: i32, vy: i32) -> Option<(u32, u32)> {
        self.contains(vx, vy)
            .then(|| ((vx - self.origin_x) as u32, (vy - self.origin_y) as u32))
    }

    /// Monitor-local pixel -> virtual point.
    pub fn virtual_point(&self, lx: u32, ly: u32) -> (i32, i32) {
        (self.origin_x + lx as i32, self.origin_y + ly as i32)
    }
}

/// The monitor containing a signed virtual point, if any.
pub fn containing_monitor(monitors: &[MonitorRect], vx: i32, vy: i32) -> Option<&MonitorRect> {
    monitors.iter().find(|m| m.contains(vx, vy))
}

const fn default_screen_width() -> u32 {
    1920
}

const fn default_screen_height() -> u32 {
    1080
}

impl Layout {
    pub fn validate(&self) -> Result<(), String> {
        if self.screens.len() > 64 {
            return Err("layout contains more than 64 screens".into());
        }
        let mut ids = std::collections::HashSet::new();
        let mut positions = std::collections::HashSet::new();
        for screen in &self.screens {
            if screen.name.trim().is_empty() {
                return Err(format!("screen {:?} has an empty name", screen.id));
            }
            if screen.width == 0 || screen.height == 0 {
                return Err(format!("screen {:?} has an empty geometry", screen.id));
            }
            if !ids.insert(screen.id) {
                return Err(format!("duplicate screen id {:?}", screen.id));
            }
            if !positions.insert((screen.x, screen.y)) {
                return Err(format!(
                    "duplicate screen position ({}, {})",
                    screen.x, screen.y
                ));
            }
        }
        if let Some(self_screen) = self.self_screen {
            if !ids.contains(&self_screen) {
                return Err(format!(
                    "self screen {:?} is not in the layout",
                    self_screen
                ));
            }
        }
        Ok(())
    }

    /// Given my current cursor position and a movement crossing my edge,
    /// decide which neighbouring screen (if any) receives control.
    pub fn neighbor_for_edge(&self, me: ScreenId, edge: Edge) -> Option<ScreenId> {
        // Spatial axis toggles: a disabled axis has no neighbours at
        // all (the router then clamps at that edge, like a bare desk edge).
        match edge {
            Edge::Left | Edge::Right if !self.horizontal_edges => return None,
            Edge::Top | Edge::Bottom if !self.vertical_edges => return None,
            _ => {}
        }
        let mine = self.screens.iter().find(|s| s.id == me)?;
        let (dx, dy) = match edge {
            Edge::Left => (-1, 0),
            Edge::Right => (1, 0),
            Edge::Top => (0, -1),
            Edge::Bottom => (0, 1),
        };
        let tx = mine.x + dx;
        let ty = mine.y + dy;
        if let Some(id) = self
            .screens
            .iter()
            .find(|s| s.x == tx && s.y == ty)
            .map(|s| s.id)
        {
            return Some(id);
        }
        // Real arrangements often keep a visual gap between cells (the
        // saved grid used columns 0/2/4). A strict x±1 lookup then finds
        // no neighbour at all and EVERY crossing is refused — the user
        // sees "Mint cannot enter Windows". Treat the nearest screen in
        // that direction on the same row/column as the neighbour. Exact
        // adjacency still wins above; this only heals gaps.
        let along_x = |s: &Screen| match edge {
            Edge::Left => s.x < mine.x,
            Edge::Right => s.x > mine.x,
            _ => false,
        };
        let along_y = |s: &Screen| match edge {
            Edge::Top => s.y < mine.y,
            Edge::Bottom => s.y > mine.y,
            _ => false,
        };
        let nearest = self
            .screens
            .iter()
            .filter(|s| match edge {
                Edge::Left | Edge::Right => s.y == mine.y && along_x(s),
                Edge::Top | Edge::Bottom => s.x == mine.x && along_y(s),
            })
            .min_by_key(|s| (s.x - mine.x).unsigned_abs() + (s.y - mine.y).unsigned_abs())
            .map(|s| s.id);
        if nearest.is_some() {
            return nearest;
        }
        // Multi-node wrap-around: with three or more machines the last
        // computer on a row re-enters the first computer's left edge (and
        // vice versa). Two-device links deliberately keep strict clamping —
        // wrapping there would let a right-edge brush teleport home.
        if self.wrap_edges && self.screens.len() >= 3 {
            match edge {
                Edge::Left | Edge::Right => {
                    let row: Vec<&Screen> = self.screens.iter().filter(|s| s.y == mine.y).collect();
                    // A row holding only this screen wraps onto itself;
                    // wrapping requires at least two screens in the row
                    // (and never targets self).
                    if row.len() >= 2 {
                        let min_x = row.iter().map(|s| s.x).min();
                        let max_x = row.iter().map(|s| s.x).max();
                        let wrapped = match edge {
                            Edge::Right if max_x == Some(mine.x) => min_x,
                            Edge::Left if min_x == Some(mine.x) => max_x,
                            _ => None,
                        };
                        if let Some(x) = wrapped {
                            return self
                                .screens
                                .iter()
                                .find(|s| s.x == x && s.y == mine.y)
                                .map(|s| s.id)
                                .filter(|id| *id != me);
                        }
                    }
                }
                Edge::Top | Edge::Bottom => {
                    // Same wrap on columns: the bottom of the last row
                    // re-enters the top of the first row (and vice versa).
                    let col: Vec<&Screen> = self.screens.iter().filter(|s| s.x == mine.x).collect();
                    if col.len() >= 2 {
                        let min_y = col.iter().map(|s| s.y).min();
                        let max_y = col.iter().map(|s| s.y).max();
                        let wrapped = match edge {
                            Edge::Bottom if max_y == Some(mine.y) => min_y,
                            Edge::Top if min_y == Some(mine.y) => max_y,
                            _ => None,
                        };
                        if let Some(y) = wrapped {
                            return self
                                .screens
                                .iter()
                                .find(|s| s.x == mine.x && s.y == y)
                                .map(|s| s.id)
                                .filter(|id| *id != me);
                        }
                    }
                }
            }
        }
        None
    }

    /// True when the layout links exactly one peer screen (the normal
    /// two-machine link). This is a COUNTING helper for UI hints and the
    /// push-through return rule — it does NOT mean "any edge crosses".
    /// Routing is always strict grid (see [`Layout::edge_target`]).
    pub fn single_peer_screen(&self) -> Option<ScreenId> {
        let mut found = None;
        for screen in &self.screens {
            if screen.peer_fingerprint.is_some() {
                if found.is_some() {
                    return None;
                }
                found = Some(screen.id);
            }
        }
        found
    }

    /// Edge target on the arranged grid ONLY: a crossing opens solely
    /// through the edge that faces a real arranged neighbour
    /// (Deskflow/MWB parity). Brushing the top edge of a side-by-side
    /// link clamps the cursor — it must never fling control to the other
    /// computer — and motion off any unarranged edge stays local. The old
    /// single-peer "any edge crosses" fallback is gone on purpose: it
    /// turned every top-edge brush into a phantom crossing.
    pub fn edge_target(&self, me: ScreenId, edge: Edge) -> Option<ScreenId> {
        self.neighbor_for_edge(me, edge)
    }
    pub fn screen(&self, id: ScreenId) -> Option<&Screen> {
        self.screens.iter().find(|screen| screen.id == id)
    }

    /// Adopt measured pixel dims for one screen (Deskflow `getShape`
    /// parity: the platform reports its real geometry instead of trusting
    /// the 1920x1080 fallback). A virtual edge computed from wrong dims
    /// is the whole "exits while visibly far from the edge" class, on
    /// either computer. Returns false when the id is unknown or a dim
    /// is zero (layout left untouched).
    pub fn set_screen_size(&mut self, id: ScreenId, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        let Some(screen) = self.screens.iter_mut().find(|screen| screen.id == id) else {
            return false;
        };
        screen.width = width;
        screen.height = height;
        true
    }

    /// Look a screen up by device name. Handoff routing uses this — never a
    /// bare number — so both sides agree on WHO is driven even when their
    /// local numbering differs.
    pub fn screen_by_name(&self, name: &str) -> Option<&Screen> {
        self.screens.iter().find(|screen| screen.name == name)
    }

    pub fn self_screen(&self) -> Option<&Screen> {
        self.self_screen.and_then(|id| self.screen(id))
    }

    /// Default two-screen arrangement for a fresh pairing: this machine at
    /// (0,0), the peer at (1,0) on its RIGHT. This is the dialer-side
    /// (Machine-1) default; the station side mirrors it to the left (see
    /// the UI's inbound auto-arrangement). Every machine numbers itself 1
    /// and its first peer 2 — handoffs travel by device name and numbers
    /// are local-only.
    pub fn pair_default(self_name: &str, peer_name: &str, peer_fingerprint: &str) -> Self {
        Self {
            screens: vec![
                Screen {
                    id: SELF_SCREEN_ID,
                    name: display_name(self_name, "This computer"),
                    x: 0,
                    y: 0,
                    width: default_screen_width(),
                    height: default_screen_height(),
                    peer_fingerprint: None,
                },
                Screen {
                    id: FIRST_PEER_SCREEN_ID,
                    name: display_name(peer_name, "Other computer"),
                    x: 1,
                    y: 0,
                    width: default_screen_width(),
                    height: default_screen_height(),
                    peer_fingerprint: Some(peer_fingerprint.to_ascii_lowercase()),
                },
            ],
            self_screen: Some(SELF_SCREEN_ID),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        }
    }

    /// Which edge of the self screen leads to a linked peer screen, if any.
    /// (Display helper for icons and texts; the router crosses exactly
    /// these arranged facing edges — see [`Layout::edge_target`].)
    pub fn peer_exit_edge(&self) -> Option<Edge> {
        let me = self.self_screen?;
        [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
            .into_iter()
            .find(|edge| {
                self.neighbor_for_edge(me, *edge).is_some_and(|id| {
                    self.screen(id)
                        .is_some_and(|screen| screen.peer_fingerprint.is_some())
                })
            })
    }

    /// Where the screen for one peer fingerprint sits relative to self.
    pub fn side_of_peer(&self, fingerprint: &str) -> Option<Edge> {
        let me = self.self_screen.and_then(|id| self.screen(id))?;
        let peer = self
            .screens
            .iter()
            .find(|screen| screen.peer_fingerprint.as_deref() == Some(fingerprint))?;
        if peer.x < me.x {
            Some(Edge::Left)
        } else if peer.x > me.x {
            Some(Edge::Right)
        } else if peer.y < me.y {
            Some(Edge::Top)
        } else if peer.y > me.y {
            Some(Edge::Bottom)
        } else {
            None
        }
    }

    /// Adopt a live linked peer into a saved arrangement without
    /// flattening a custom multi-screen mesh.
    ///
    /// - A screen already carrying `fingerprint` (case-insensitive) keeps
    ///   its position/geometry and is refreshed to the live device name.
    /// - A missing fingerprint in a two-machine arrangement replaces the
    ///   single stale peer slot in place (preserving its id, cell and
    ///   geometry). This is the re-pair / ghost-identity shape: the old
    ///   fingerprint can no longer verify, and leaving it makes every
    ///   crossing target an offline identity.
    /// - In any larger mesh a new linked screen is appended at the nearest
    ///   free cell on `side` of self; existing screens are never moved or
    ///   deleted.
    ///
    /// Returns whether the layout changed. Never persists; callers decide
    /// whether the mutation is in-memory only (topology child) or saved
    /// (UI arrangement sync).
    pub fn adopt_linked_peer(
        &mut self,
        name: &str,
        fingerprint: &str,
        side: Edge,
    ) -> Result<bool, String> {
        let fp = fingerprint.trim().to_ascii_lowercase();
        if fp.is_empty() {
            return Err("linked peer fingerprint is empty".into());
        }
        let live_name = match name.trim() {
            "" => format!("peer-{}", fp.chars().take(8).collect::<String>()),
            trimmed => trimmed.to_owned(),
        };
        let self_id = self
            .self_screen
            .filter(|id| self.screen(*id).is_some())
            .ok_or_else(|| "layout has no local screen".to_string())?;
        if let Some(screen) = self.screens.iter_mut().find(|screen| {
            screen.id != self_id
                && screen
                    .peer_fingerprint
                    .as_deref()
                    .is_some_and(|stored| stored.eq_ignore_ascii_case(&fp))
        }) {
            let mut changed = false;
            if screen.name != live_name {
                screen.name = live_name;
                changed = true;
            }
            if screen.peer_fingerprint.as_deref() != Some(fp.as_str()) {
                screen.peer_fingerprint = Some(fp);
                changed = true;
            }
            return Ok(changed);
        }
        let me = self
            .screen(self_id)
            .cloned()
            .ok_or_else(|| "layout has no local screen".to_string())?;
        // Pair layout with one stale peer slot: reuse the slot rather than
        // growing a second peer screen beside an offline ghost.
        if self.screens.len() == 2 {
            if let Some(screen) = self
                .screens
                .iter_mut()
                .find(|screen| screen.id != self_id)
            {
                screen.name = live_name;
                screen.peer_fingerprint = Some(fp);
                return Ok(true);
            }
        }
        let mut x = me.x;
        let mut y = me.y;
        let mut placed = None;
        for _ in 0..=self.screens.len() {
            match side {
                Edge::Left => x = x.saturating_sub(1),
                Edge::Right => x = x.saturating_add(1),
                Edge::Top => y = y.saturating_sub(1),
                Edge::Bottom => y = y.saturating_add(1),
            }
            if !self
                .screens
                .iter()
                .any(|screen| screen.x == x && screen.y == y)
            {
                placed = Some((x, y));
                break;
            }
        }
        let (x, y) = placed.ok_or_else(|| "no free cell beside the local screen".to_string())?;
        let id = self.next_screen_id();
        self.screens.push(Screen {
            id,
            name: live_name,
            x,
            y,
            width: default_screen_width(),
            height: default_screen_height(),
            peer_fingerprint: Some(fp),
        });
        Ok(true)
    }

    /// Next free screen id (one past the current maximum, starting at 1).
    /// Arrangement edits use this so added screens never collide, on any
    /// machine, under the global-id convention.
    pub fn next_screen_id(&self) -> ScreenId {
        let max = self
            .screens
            .iter()
            .map(|screen| screen.id.0)
            .max()
            .unwrap_or(0);
        ScreenId(max.saturating_add(1).max(1))
    }

    /// Move one linked peer screen to the given side of the self screen
    /// (the arrangement UI). The change is validated: colliding with
    /// another screen is refused instead of silently overlapping.
    pub fn place_peer(&mut self, fingerprint: &str, side: Edge) -> Result<(), String> {
        let me = self
            .self_screen
            .and_then(|id| self.screen(id))
            .ok_or_else(|| "layout has no local screen".to_string())?;
        let (x, y) = match side {
            Edge::Left => (me.x - 1, me.y),
            Edge::Right => (me.x + 1, me.y),
            Edge::Top => (me.x, me.y - 1),
            Edge::Bottom => (me.x, me.y + 1),
        };
        if self.screens.iter().any(|screen| {
            screen.peer_fingerprint.as_deref() != Some(fingerprint)
                && screen.x == x
                && screen.y == y
        }) {
            return Err("another screen already occupies that position".into());
        }
        let peer = self
            .screens
            .iter_mut()
            .find(|screen| screen.peer_fingerprint.as_deref() == Some(fingerprint))
            .ok_or_else(|| "layout has no linked peer screen".to_string())?;
        peer.x = x;
        peer.y = y;
        Ok(())
    }

    /// Shared mode-aware target rule (router + stateless receiver hop):
    /// the arranged grid neighbour wins; on a lone-peer link in Double
    /// mode the other horizontal outer edge also leads to the peer.
    fn crossing_target_for(
        &self,
        me: ScreenId,
        edge: Edge,
        edge_mode: EdgeMode,
    ) -> Option<ScreenId> {
        if let Some(neighbour) = self.neighbor_for_edge(me, edge) {
            return Some(neighbour);
        }
        if edge_mode == EdgeMode::Double && matches!(edge, Edge::Left | Edge::Right) {
            // The axis toggle gates this fallback too: with horizontal
            // edges off, a lone-pair Double link must clamp at both
            // horizontal outer edges instead of crossing anyway.
            // (wrap_edges stays independent: it governs 3+-screen
            // wrap-around, not the pair return path.)
            if !self.horizontal_edges {
                return None;
            }
            let peer = self.single_peer_screen()?;
            if peer != me {
                return Some(peer);
            }
        }
        None
    }

    /// Resolve a relative motion that would leave `screen_id`. This stateless
    /// form is used by a receiver to request the next network hop while the
    /// stateful `EdgeRouter` is used by the controller.
    #[allow(clippy::too_many_arguments)]
    pub fn handoff_for_motion(
        &self,
        screen_id: ScreenId,
        x: u32,
        y: u32,
        dx: i32,
        dy: i32,
        edge_mode: EdgeMode,
        double_style: DoubleEdgeStyle,
    ) -> Option<EdgeHandoff> {
        let screen = self.screen(screen_id)?;
        let x = x.min(screen.width - 1);
        let y = y.min(screen.height - 1);
        let next_x = i64::from(x) + i64::from(dx);
        let next_y = i64::from(y) + i64::from(dy);
        let edge = if next_x < 0 {
            Edge::Left
        } else if next_x >= i64::from(screen.width) {
            Edge::Right
        } else if next_y < 0 {
            Edge::Top
        } else if next_y >= i64::from(screen.height) {
            Edge::Bottom
        } else {
            return None;
        };
        let target = self.crossing_target_for(screen_id, edge, edge_mode)?;
        let target_screen = self.screen(target)?;
        let along = match edge {
            Edge::Left | Edge::Right => y,
            Edge::Top | Edge::Bottom => x,
        };
        let source_span = match edge {
            Edge::Left | Edge::Right => screen.height,
            Edge::Top | Edge::Bottom => screen.width,
        };
        let target_span = match edge {
            Edge::Left | Edge::Right => target_screen.height,
            Edge::Top | Edge::Bottom => target_screen.width,
        };
        let mapped = map_coordinate(along, source_span, target_span);
        // Double-edge entry discipline (see DoubleEdgeStyle): Mirror
        // inverts the crossing (exit Left lands at the peer's Right edge
        // and vice versa).
        let entry = double_style.entry_for_exit(edge);
        let (target_x, target_y) =
            entry_target_coords(entry.opposite(), target_screen, mapped, ENTRY_INSET_PX);
        Some(EdgeHandoff {
            from: screen_id,
            target,
            edge,
            target_x,
            target_y,
        })
    }
}

/// Deterministic side for a peer from BOTH fingerprints, so whichever
/// machine arranges first the two always place each other on opposite
/// sides (mirror-consistent). Used by arrival adoption and legacy-grid
/// healing; pure for tests.
pub fn reciprocal_peer_side(my_fingerprint: &str, peer_fingerprint: &str) -> Edge {
    if my_fingerprint.trim().to_ascii_lowercase() < peer_fingerprint.trim().to_ascii_lowercase() {
        Edge::Right
    } else {
        Edge::Left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeHandoff {
    pub from: ScreenId,
    pub target: ScreenId,
    pub edge: Edge,
    pub target_x: u32,
    pub target_y: u32,
}

/// Result of routing one physical input event through a configured topology.
/// Local events are intentionally returned to the caller rather than silently
/// discarded; the platform capture backend decides whether the local event is
/// suppressed after a remote handoff is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutedEvent {
    Local(InputEvent),
    Forward {
        target: ScreenId,
        event: InputEvent,
    },
    Handoff {
        from: ScreenId,
        target: ScreenId,
        edge: Edge,
        /// Position on the target screen at the moment of handoff.
        target_x: u32,
        target_y: u32,
        event: InputEvent,
    },
    /// The virtual remote cursor overflowed while a remote screen was
    /// driven: the caller ends the episode and restores the saved local
    /// position (edge return, no network round trip). Fires only for an
    /// ARMED home-facing overflow (see the router's Schmitt trigger), so
    /// post-entry jitter can never produce one. Carries the PRE-restore
    /// Schmitt state (entry edge + armed flag as they were when the
    /// return fired): the router clears both during restore, so reading
    /// them after the fact can only ever print None/false — which is
    /// exactly the vacuous telemetry that hid every return-path
    /// misdiagnosis before this.
    ReturnHome {
        from: ScreenId,
        edge: Edge,
        entry_edge: Option<Edge>,
        armed: bool,
    },
}

/// Stateful edge router for a local controller. It tracks the cursor in the
/// configured logical geometry and keeps forwarding keyboard/button events to
/// the active remote screen until the caller explicitly returns control.
#[derive(Debug, Clone)]
pub struct EdgeRouter {
    layout: Layout,
    local_screen: ScreenId,
    current_screen: ScreenId,
    cursor_x: u32,
    cursor_y: u32,
    local_cursor_x: u32,
    local_cursor_y: u32,
    active_remote: Option<ScreenId>,
    /// Remote edge this drive entered through (Mirror: the local exit
    /// edge's opposite). Starts DISARMED:
    /// overflow there clamps until the cursor settles inside (see
    /// SETTLE_PX), which arms the return. Entry always faces home by
    /// grid symmetry, so arming exactly this edge is the whole snap-back
    /// fix — and Mirror double-edge additionally returns through the
    /// other horizontal edge (see the return rule in route()).
    entry_edge: Option<Edge>,
    /// True once the cursor has moved SETTLE_PX inside from the entry
    /// edge (or the peer placed us while driving). Only an armed,
    /// home-facing overflow returns.
    return_armed: bool,
    /// Net home-ward overflow px accumulated while UNARMED (see
    /// RETURN_PUSH_PX): the escape hatch. Reset on any inside movement,
    /// on arming, and on every new handoff.
    return_accum: i64,
    /// Armed-return brush guard: overflow px past the home-facing edge
    /// on the current outward run (see RETURN_EDGE_PX). A 1px brush of
    /// the boundary after settling must not end the drive — entries land
    /// ON the edge, so all early roaming happens right beside it, and an
    /// instant rule turns every roam into a snap-back cycle (push, cross,
    /// brush, die, re-push: the sticky-entry feel). Only sustained
    /// outward pressure returns. Reset on any inside movement, on edge
    /// switch, and on every new handoff.
    return_edge: Option<Edge>,
    return_edge_accum: i64,
    /// Which edges may open a crossing (Single = arranged facing edge
    /// only; Double = both horizontal outer edges on a lone-peer link).
    /// Return hysteresis is identical in both modes.
    edge_mode: EdgeMode,
    /// Double-edge entry discipline (see [`DoubleEdgeStyle`]): Mirror
    /// inverts every crossing. Only read in Double mode on a lone-peer link.
    double_style: DoubleEdgeStyle,
    /// Push-through streak toward one edge: the edge of the current
    /// outward run and the accumulated overflow px. A Handoff fires only
    /// once the run reaches EDGE_PUSH_PX (see above); coming back inside
    /// or switching edge restarts the run from zero.
    push_edge: Option<Edge>,
    push_accum: i64,
    /// Sustained-pressure window for the ARMED home-facing return (see
    /// set_return_hold). Zero keeps the event-only rule (byte-identical
    /// to every release before this knob, so pure router tests stay
    /// deterministic); the daemon opts in with a real window. Without it
    /// the natural post-crossing pull-back — the physical mouse has to
    /// come back to the desk while the remote cursor starts one inset
    /// inside the edge — reads as "come inside, then push back out" and
    /// snap-control home mid-roam.
    return_hold: std::time::Duration,
    /// When the current home-facing overflow run began (see return_hold).
    return_run_since: Option<std::time::Instant>,
    /// Post-handoff grace (see set_handoff_grace): for this long after a
    /// crossing commits, home-facing overflow CLAMPS instead of
    /// returning. The entry lands one inset inside the edge, so the
    /// crossing's own fling tail and the immediate reposition pull-back
    /// both overflow the entry edge within the first few hundred
    /// milliseconds — clamping that window is what makes a crossing stick.
    handoff_grace: std::time::Duration,
    /// When the last handoff committed (see handoff_grace).
    handoff_at: Option<std::time::Instant>,
    /// Overshoot entry (see overshoot_entry_inset): entries land at the
    /// edge pixel plus the crossing overshoot, so the router's virtual
    /// cursor equals the receiver's tracked cursor exactly. Default ON;
    /// the daemon turns it OFF when a session negotiates against an
    /// older peer that expects the legacy fixed-inset wirepoint.
    overshoot_entry: bool,
    /// Deskflow-style screen lock (ScrollLock): while set, no edge crossing
    /// opens a new handoff — the cursor stays where it is. Locking never
    /// strands control remotely: engaging it returns home first (see the
    /// daemon handoff arm), so the lock always means "held locally".
    locked: bool,
    /// Fresh-entry gate: a controller born with its cursor already parked
    /// at a facing edge must not cross on resting noise — the cursor has
    /// to come comfortably inside first, then push out deliberately.
    /// (Live shape: a respawned child inherits the pointer sitting at the
    /// edge from a previous session and instantly re-opens a zombie
    /// drive.) Cleared once the cursor is observed beyond EDGE_PUSH_PX
    /// of every crossable edge; set only by set_local_cursor_position.
    startup_gate: bool,
    /// Post-return refractory: the edge a ReturnHome just came home
    /// through. A return followed by the SAME outward push is one held
    /// shove, not a deliberate re-cross — without this the return lands
    /// home and the still-held push instantly re-opens the edge, so the
    /// drive ping-pongs back into the peer on the same motion and the
    /// user never sees home at all ("push out the far edge, end up back
    /// at the entry edge"). While set, that edge clamps instead of
    /// handing off, until the cursor has come back inside past
    /// POST_RETURN_CLEAR_PX (a pull-back-then-push recrosses at once).
    /// Set only by ReturnHome; cleared by coming inside, by any fresh
    /// handoff, and by explicit cursor placement.
    post_return_edge: Option<Edge>,
    /// When that refractory began (see [`POST_RETURN_HOLD_MS`]): the
    /// gate holds pushes only for a short window after the return, so a
    /// held shove cannot bounce the drive while a deliberate second
    /// drag crosses in well under a second.
    post_return_at: Option<std::time::Instant>,
    /// Last silent local clamp (see [`ClampReason`]): which gate held a
    /// would-be crossing and where. The daemon reads this after every
    /// locally-routed motion and logs it rate-limited, so a stuck edge
    /// names itself in the journal instead of reading as a dead mouse.
    last_clamp: Option<ClampStamp>,
    /// Last truth re-pin that restarted an active push run (see
    /// RESYNC_DIVERGE_PX): the jump size and where it landed. Systematic
    /// large jumps here mean the OS truth scale disagrees with the
    /// captured deltas (HiDPI/transform), and every near-edge push dies
    /// silently — the journal must show it.
    last_resync_reset: Option<ResyncReset>,
}

/// Why one motion step stayed local instead of opening a crossing.
/// Every variant is a SILENT clamp by default (no journal line at the
/// call site): the daemon reports them rate-limited via
/// [`EdgeRouter::last_clamp`], so normal accumulation
/// ([`ClampReason::PushBudget`]) stays quiet while gates that can wedge
/// a real push (startup, refractory, lock, unlinked edge) get named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClampReason {
    /// Screen lock held: nothing crosses by design.
    Locked,
    /// The overflow edge faces no linked screen in this mode.
    NoTarget,
    /// Fresh-entry gate: seeded at the edge, must come inside first.
    StartupGate,
    /// Post-return refractory on the landing edge.
    PostReturn,
    /// Ordinary push-budget accumulation (not yet at EDGE_PUSH_PX).
    PushBudget,
}

/// One recorded silent clamp: what held, which edge overflowed, by how
/// far, and where the virtual cursor sat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClampStamp {
    pub reason: ClampReason,
    pub edge: Edge,
    pub overflow_px: i64,
    pub cursor_x: u32,
    pub cursor_y: u32,
}

/// One recorded push-run restart by a truth re-pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResyncReset {
    pub jump_px: u32,
    pub cursor_x: u32,
    pub cursor_y: u32,
}

impl EdgeRouter {
    pub fn new(layout: Layout) -> Result<Self, String> {
        layout.validate()?;
        let current_screen = layout
            .self_screen
            .or_else(|| layout.screens.first().map(|screen| screen.id))
            .ok_or_else(|| "layout has no local screen".to_string())?;
        let (screen_width, screen_height) = layout
            .screen(current_screen)
            .map(|screen| (screen.width, screen.height))
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        Ok(Self {
            layout,
            local_screen: current_screen,
            current_screen,
            cursor_x: screen_width / 2,
            cursor_y: screen_height / 2,
            local_cursor_x: screen_width / 2,
            local_cursor_y: screen_height / 2,
            active_remote: None,
            entry_edge: None,
            return_armed: false,
            return_accum: 0,
            return_edge: None,
            return_edge_accum: 0,
            edge_mode: EdgeMode::Double,
            double_style: DoubleEdgeStyle::Mirror,
            push_edge: None,
            push_accum: 0,
            return_hold: std::time::Duration::ZERO,
            return_run_since: None,
            handoff_grace: std::time::Duration::ZERO,
            handoff_at: None,
            overshoot_entry: true,
            locked: false,
            startup_gate: false,
            post_return_edge: None,
            post_return_at: None,
            last_clamp: None,
            last_resync_reset: None,
        })
    }

    /// Arm the sustained-pressure window on the ARMED home-facing return
    /// (see the field). The daemon sets a real window so a flap of the
    /// physical mouse on its way back to the desk cannot end the drive;
    /// a deliberate "push back out" holds the boundary far longer.
    /// Zero (the default) keeps the historical event-only rule.
    pub fn set_return_hold(&mut self, hold: std::time::Duration) {
        self.return_hold = hold;
    }

    /// Arm the post-handoff grace (see the field): home-facing overflow
    /// clamps for this long after each crossing. Zero (default) keeps the
    /// historical behavior.
    pub fn set_handoff_grace(&mut self, grace: std::time::Duration) {
        self.handoff_grace = grace;
    }

    /// Toggle overshoot entry (see the field). The daemon sets this from
    /// the negotiated session capability each time a drive activates.
    pub fn set_overshoot_entry(&mut self, on: bool) {
        self.overshoot_entry = on;
    }

    pub fn overshoot_entry_enabled(&self) -> bool {
        self.overshoot_entry
    }

    /// Whether a home-facing overflow is currently held off by the
    /// post-handoff grace (see handoff_grace).
    fn in_handoff_grace(&self) -> bool {
        !self.handoff_grace.is_zero()
            && self
                .handoff_at
                .is_some_and(|when| when.elapsed() < self.handoff_grace)
    }

    /// Engage or release the screen lock. Locking only affects FUTURE
    /// crossings (the caller returns home first); unlocking resumes.
    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn current_screen(&self) -> ScreenId {
        self.current_screen
    }

    pub fn local_screen(&self) -> ScreenId {
        self.local_screen
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn active_remote(&self) -> Option<ScreenId> {
        self.active_remote
    }

    /// Why the next home-facing overflow would (or would not) return:
    /// the entry edge and whether the cursor has settled inside since.
    /// Logged with every edge return so the journal proves design
    /// (armed brush of the boundary) versus bug (unarmed fire).
    pub fn return_state(&self) -> (Option<Edge>, bool) {
        (self.entry_edge, self.return_armed)
    }

    /// True when the virtual cursor sits within `margin_px` of an edge
    /// that would open a crossing. The daemon affords a per-event OS
    /// truth resync exactly there — near-edge overflow is computed from
    /// this position, so staleness there is what fires phantom
    /// crossings — while keeping the cheap throttle everywhere else.
    /// Only while local and unlocked; driving and locked states never
    /// cross.
    pub fn near_crossing_edge(&self, margin_px: u32) -> bool {
        if self.active_remote.is_some() || self.current_screen != self.local_screen || self.locked {
            return false;
        }
        let Some(screen) = self.layout.screen(self.current_screen) else {
            return false;
        };
        let margin = i64::from(margin_px);
        let distances = [
            (Edge::Left, i64::from(self.cursor_x)),
            (
                Edge::Right,
                i64::from(screen.width.saturating_sub(1)) - i64::from(self.cursor_x),
            ),
            (Edge::Top, i64::from(self.cursor_y)),
            (
                Edge::Bottom,
                i64::from(screen.height.saturating_sub(1)) - i64::from(self.cursor_y),
            ),
        ];
        distances.iter().any(|(edge, distance)| {
            *distance <= margin && self.crossing_target(self.current_screen, *edge).is_some()
        })
    }

    /// Switch the crossing discipline live (the Settings toggle): Single
    /// crosses only the arranged facing edge; Double additionally opens
    /// the other horizontal outer edge to the lone peer on a two-machine
    /// link. Applies to the NEXT handoff; an active drive keeps the edge
    /// it entered through.
    pub fn set_edge_mode(&mut self, mode: EdgeMode) {
        self.edge_mode = mode;
    }

    /// Switch the double-edge entry discipline live: Mirror inverts every
    /// crossing (exit Left enters the peer at its Right edge and vice versa).
    /// Applies to the NEXT handoff; an active drive keeps the edge it entered
    /// through.
    pub fn set_double_style(&mut self, style: DoubleEdgeStyle) {
        self.double_style = style;
    }

    /// Replace the screen arrangement live (drag-and-drop placement):
    /// subsequent crossings and returns follow the new geometry with no
    /// relink. Measured pixel dims are carried over for every screen that
    /// survives the edit — placement changes coordinates, never geometry
    /// truth (the daemon adopts real screen sizes and peer-advertised
    /// sizes after startup). Refused while a drive is active: that drive
    /// keeps the arrangement it entered under, and the caller retries
    /// once control is home.
    pub fn set_layout(&mut self, mut layout: Layout) -> Result<(), String> {
        layout.validate()?;
        if self.active_remote.is_some() {
            return Err("a drive is active".into());
        }
        if layout.screen(self.local_screen).is_none() {
            return Err("new layout does not contain this computer's screen".into());
        }
        for screen in &mut layout.screens {
            if let Some(old) = self.layout.screen(screen.id) {
                screen.width = old.width;
                screen.height = old.height;
            }
        }
        self.layout = layout;
        self.current_screen = self.local_screen;
        let (width, height) = self
            .layout
            .screen(self.local_screen)
            .map(|screen| (screen.width, screen.height))
            .ok_or_else(|| "local screen is missing from the new layout".to_string())?;
        self.cursor_x = self.cursor_x.min(width.saturating_sub(1));
        self.cursor_y = self.cursor_y.min(height.saturating_sub(1));
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        self.entry_edge = None;
        self.return_armed = false;
        self.return_accum = 0;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.push_edge = None;
        self.push_accum = 0;
        self.post_return_edge = None;
        self.post_return_at = None;
        Ok(())
    }

    /// Mode-aware crossing target for the router: the arranged grid
    /// neighbour wins; on a lone-peer link in Double mode the other
    /// horizontal outer edge also leads to the peer. Top/bottom never
    /// cross implicitly, in any mode; grids are facing-only in both.
    fn crossing_target(&self, me: ScreenId, edge: Edge) -> Option<ScreenId> {
        self.layout.crossing_target_for(me, edge, self.edge_mode)
    }

    pub fn screen(&self, id: ScreenId) -> Option<&Screen> {
        self.layout.screen(id)
    }

    pub fn cursor_position(&self) -> (u32, u32) {
        (self.cursor_x, self.cursor_y)
    }

    /// Return the last position owned by the local screen. A failed network
    /// handoff must restore this position rather than jumping to an arbitrary
    /// corner of the desktop.
    pub fn local_cursor_position(&self) -> (u32, u32) {
        (self.local_cursor_x, self.local_cursor_y)
    }

    /// Seed the local cursor from the platform's current pointer position.
    /// This is intentionally allowed only while control is local; a remote
    /// handoff owns the router's current coordinate until it returns.
    /// Seeds at a facing edge arm the fresh-entry gate (see the field).
    pub fn set_local_cursor_position(&mut self, x: u32, y: u32) -> Result<(), String> {
        self.seed_position(x, y, true)
    }

    /// Nudge the local cursor without touching the fresh-entry gate (see
    /// park_inside): a deliberate re-pin just inside after a refused push
    /// must not arm the gate — the very next gesture is the outward push
    /// itself, which a fresh gate would swallow and read as "stuck at the
    /// edge, cannot cross until wiggled inside first".
    pub fn place_local_cursor(&mut self, x: u32, y: u32) -> Result<(), String> {
        self.seed_position(x, y, false)
    }

    fn seed_position(&mut self, x: u32, y: u32, apply_gate: bool) -> Result<(), String> {
        if self.active_remote.is_some() {
            return Err("cannot seed cursor while a remote screen is active".into());
        }
        let (width, height) = self
            .layout
            .screen(self.local_screen)
            .map(|screen| (screen.width, screen.height))
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        self.cursor_x = x.min(width - 1);
        self.cursor_y = y.min(height - 1);
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        self.push_edge = None;
        self.push_accum = 0;
        // A fresh seed starts a fresh stuck-edge story: clamps and
        // resync history from a previous life must not report against
        // the new cursor.
        self.last_clamp = None;
        self.last_resync_reset = None;
        // Explicit placement is deliberate by construction: it lifts the
        // post-return refractory (a veto-park or a seed must never poison
        // the next deliberate push).
        self.post_return_edge = None;
        self.post_return_at = None;
        // Arm the fresh-entry gate when the seed sits at a facing edge
        // (see the field): the first gestures after (re)start must come
        // inside before any outward run can open a crossing. Deliberate
        // re-pins (see place_local_cursor) skip this: their next gesture
        // IS the outward push.
        self.startup_gate = apply_gate
            && [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
                .iter()
                .any(|edge| {
                    self.crossing_target(self.local_screen, *edge).is_some()
                        && distance_from_edge(*edge, self.cursor_x, self.cursor_y, width, height)
                            < EDGE_PUSH_PX as u32
                });
        Ok(())
    }

    /// Re-pin the virtual cursor to the OS pointer truth while local.
    /// Raw deltas keep arriving after the OS pointer has stopped at the
    /// edge, so pure integration runs AHEAD of the visible cursor — that
    /// drift is the "crosses while visibly near the edge" phantom. The
    /// daemon calls this from the live OS position ahead of routing local
    /// motion (throttled, and per-event near a crossing edge).
    ///
    /// The pin corrects a push run ONLY when it actually moves the cursor
    /// (beyond RESYNC_DIVERGE_PX): a jump means the integrated position
    /// ran away from truth (input scaling, warps, resolution change).
    /// The run gives back only the inward distance the pin owes, so a pin
    /// that barely moves — the normal case, truth and virtual agreeing at
    /// the edge while the user leans into it — keeps the run untouched.
    /// Wiping the run here made sustained pushes uncrossable (only single
    /// giant flings crossed), forcing the move-away-and-slam-back gesture;
    /// that was the 0.9.5 edge regression. Phantom overflow is now refused
    /// where it matters, at the crossing itself (the daemon's truth gate).
    pub fn resync_if_local(&mut self, x: u32, y: u32) {
        if self.active_remote.is_some() || self.current_screen != self.local_screen {
            return;
        }
        let Some(screen) = self.layout.screen(self.local_screen) else {
            return;
        };
        let screen_width = screen.width;
        let screen_height = screen.height;
        let old_x = self.cursor_x;
        let old_y = self.cursor_y;
        let pinned_x = x.min(screen_width - 1);
        let pinned_y = y.min(screen_height - 1);
        let moved = pinned_x
            .abs_diff(self.cursor_x)
            .max(pinned_y.abs_diff(self.cursor_y));
        self.cursor_x = pinned_x;
        self.cursor_y = pinned_y;
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        if moved > RESYNC_DIVERGE_PX {
            // Record run corrections for the stuck-edge telemetry (see
            // last_resync_reset): only an ACTIVE run matters — a pin with
            // nothing saved up is ordinary tracking.
            if self.push_edge.is_some() && self.push_accum != 0 {
                self.last_resync_reset = Some(ResyncReset {
                    jump_px: moved,
                    cursor_x: self.cursor_x,
                    cursor_y: self.cursor_y,
                });
            }
            // Correct the push run instead of wiping it: the budget is
            // credited in pixels of travel toward the edge, so a pin that
            // pulls the cursor back inside owes back only that distance.
            // Wiping was the "slide two or three times" edge crossing:
            // on an X11 sender the integrated cursor routinely diverges a
            // few px from pointer truth mid-push, every near-edge resync
            // restarted the run, and only pushes that fit inside one
            // resync window ever crossed. A pin that moves the cursor
            // forward (truth closer to the edge) leaves the run untouched;
            // the daemon's truth-at-crossing gate still refuses any
            // handoff whose visible pointer is not at the edge.
            if let Some(edge) = self.push_edge {
                let before = distance_from_edge(edge, old_x, old_y, screen_width, screen_height);
                let after =
                    distance_from_edge(edge, pinned_x, pinned_y, screen_width, screen_height);
                self.push_accum -= i64::from(after.saturating_sub(before));
                if self.push_accum <= 0 {
                    self.push_edge = None;
                    self.push_accum = 0;
                }
            }
        }
    }

    /// Adopt this machine's measured screen size into the layout (called
    /// once per controller start, before the cursor seed). Without it the
    /// router works in fallback dims while the pointer lives in physical
    /// ones, and the crossing edge sits where no visible edge is. Clamps
    /// the tracked cursors into the new dims and restarts any push run.
    /// Returns the dims now in force for the local screen.
    pub fn adopt_local_screen_size(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if !self
            .layout
            .set_screen_size(self.local_screen, width, height)
        {
            return None;
        }
        let screen = self
            .layout
            .screen(self.local_screen)
            .expect("EdgeRouter invariant: local screen exists");
        self.cursor_x = self.cursor_x.min(screen.width - 1);
        self.cursor_y = self.cursor_y.min(screen.height - 1);
        self.local_cursor_x = self.local_cursor_x.min(screen.width - 1);
        self.local_cursor_y = self.local_cursor_y.min(screen.height - 1);
        self.push_edge = None;
        self.push_accum = 0;
        Some((screen.width, screen.height))
    }

    /// Adopt the PEER's advertised screen size into the layout (Hello
    /// geometry, never the configured fallback). The driver tracks the
    /// remote cursor, maps entry points, and maps return heights against
    /// the PEER screen's dims: with the stale 1920x1080 fallback in force
    /// while both machines measure smaller truth (1536x864 / 1536x960),
    /// entries land clamped to wrong heights, the virtual cursor roams a
    /// screen that does not exist (phantom mid-screen exits), and returns
    /// map through an identity that preserves nothing. Matches the peer
    /// screen by pairing fingerprint (local numbers never agree across
    /// machines). Clamps the tracked cursors into the new dims and
    /// restarts any push/return run (accumulated overflow in old pixels
    /// is meaningless in new ones). Returns the dims now in force, or
    /// None when no screen carries that fingerprint / a dim is zero.
    pub fn adopt_peer_screen_size(
        &mut self,
        fingerprint: &str,
        width: u32,
        height: u32,
    ) -> Option<(u32, u32)> {
        let id = self
            .layout
            .screens
            .iter()
            .find(|screen| screen.peer_fingerprint.as_deref() == Some(fingerprint))
            .map(|screen| screen.id)?;
        if !self.layout.set_screen_size(id, width, height) {
            return None;
        }
        let screen = self
            .layout
            .screen(id)
            .expect("EdgeRouter invariant: peer screen exists");
        // The virtual cursor only lives in peer pixels while driving
        // that peer: clamp it then, never the saved LOCAL home position
        // (clamping home into smaller peer dims would drag every return
        // inward).
        if self.current_screen == id {
            self.cursor_x = self.cursor_x.min(screen.width.saturating_sub(1));
            self.cursor_y = self.cursor_y.min(screen.height.saturating_sub(1));
        }
        self.push_edge = None;
        self.push_accum = 0;
        self.return_accum = 0;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        Some((screen.width, screen.height))
    }

    pub fn route(&mut self, event: InputEvent) -> RoutedEvent {
        if let Some(target) = self.active_remote {
            // Virtual remote cursor with a Schmitt-trigger edge return.
            // Entry parks exactly on the boundary (1px from overflow), so
            // a naive "overflow returns" rule turns every trackpad jitter
            // into an instant snap-back. Instead the ENTRY edge starts
            // DISARMED: overflow there clamps until the cursor has settled
            // SETTLE_PX inside (armed), after which overflowing the
            // home-facing edge returns. Holding outward pressure can never
            // fire — the clamped state is stable, not accumulating — so
            // there is no bounce: to return you come inside, then push
            // back out, which is the natural motion. Only the edge facing
            // home ever returns; every other edge clamps, so a driven
            // screen exits exactly where the arrangement says.
            if let InputEvent::MouseMove { dx, dy } = event {
                let from = self.current_screen;
                let Some(remote) = self.layout.screen(from) else {
                    return RoutedEvent::Forward { target, event };
                };
                let next_x = self.cursor_x as i64 + i64::from(dx);
                let next_y = self.cursor_y as i64 + i64::from(dy);
                let edge = if next_x < 0 {
                    Some(Edge::Left)
                } else if next_x >= i64::from(remote.width) {
                    Some(Edge::Right)
                } else if next_y < 0 {
                    Some(Edge::Top)
                } else if next_y >= i64::from(remote.height) {
                    Some(Edge::Bottom)
                } else {
                    None
                };
                match edge {
                    None => {
                        self.cursor_x = next_x as u32;
                        self.cursor_y = next_y as u32;
                        // Inside movement cancels any unarmed escape run
                        // AND any armed brush run: only sustained home-ward
                        // pressure returns. Sliding along the border itself
                        // (dx=0 while already clamped at x=0 or width-1) is
                        // diagonal edge pressure, not inward retreat, and
                        // keeps the accumulated return run intact.
                        let active_return_edge = self.return_edge.or(self.entry_edge);
                        if active_return_edge.is_none_or(|edge| {
                            distance_from_edge(
                                edge,
                                self.cursor_x,
                                self.cursor_y,
                                remote.width,
                                remote.height,
                            ) > 2
                        }) {
                            self.return_accum = 0;
                            self.return_edge = None;
                            self.return_edge_accum = 0;
                            self.return_run_since = None;
                        }
                        // Settling inside arms the entry edge (see above):
                        // a firm flick arms in one event, resting noise
                        // never reaches the threshold.
                        if !self.return_armed {
                            if let Some(entry) = self.entry_edge {
                                if distance_from_edge(
                                    entry,
                                    self.cursor_x,
                                    self.cursor_y,
                                    remote.width,
                                    remote.height,
                                ) >= SETTLE_PX
                                {
                                    self.return_armed = true;
                                }
                            }
                        }
                    }
                    Some(edge) => {
                        // Unarmed entry edge: clamp, stay disarmed. This is
                        // the snap-back fix: post-entry jitter and fling
                        // tails pin at the boundary instead of firing.
                        let unarmed_entry = self.entry_edge == Some(edge) && !self.return_armed;
                        // Home-facing edges return. Beyond the arranged
                        // facing edge: on a lone-peer Double link in
                        // Mirror style BOTH horizontal edges face home —
                        // that is the whole point of a double edge
                        // (exit Left, enter Right, push Right to come
                        // home), so no horizontal edge on the peer may
                        // ever dead-clamp a sustained shove. The entry
                        // edge itself still starts disarmed and clamps
                        // fling tails (see unarmed_entry below) until the
                        // cursor settles.
                        // Mirror return rule: the home-facing neighbour
                        // edge faces home, and on a lone-peer Double link
                        // both horizontal edges face home (that is the
                        // whole point of a double edge).
                        let lone_double_horizontal = self.edge_mode == EdgeMode::Double
                            && matches!(edge, Edge::Left | Edge::Right)
                            && from != self.local_screen
                            && self.layout.single_peer_screen().is_some();
                        let faces_home = self.layout.neighbor_for_edge(from, edge)
                            == Some(self.local_screen)
                            || lone_double_horizontal;
                        if faces_home && !unarmed_entry {
                            // Brush-proof armed return (see RETURN_EDGE_PX):
                            // accumulate same-edge overflow instead of
                            // firing on 1px. A brush pins at the border
                            // and keeps driving; a deliberate shove comes
                            // home. Inside movement or an edge switch
                            // restarts the run from zero.
                            let overflow = match edge {
                                Edge::Left => -next_x,
                                Edge::Right => next_x - (i64::from(remote.width) - 1),
                                Edge::Top => -next_y,
                                Edge::Bottom => next_y - (i64::from(remote.height) - 1),
                            }
                            .max(0);
                            if self.return_edge == Some(edge) {
                                // Unarmed credit cap (same spirit as the
                                // entry-side phantom guard): one giant fling
                                // that carries the cursor across the peer
                                // pins at the border instead of teleporting
                                // control home, while a sustained shove —
                                // the deliberate gesture — still gets home.
                                let credit = if self.return_armed {
                                    overflow
                                } else {
                                    overflow.min(RETURN_PUSH_PX - 1)
                                };
                                self.return_edge_accum += credit;
                            } else {
                                let credit = if self.return_armed {
                                    overflow
                                } else {
                                    overflow.min(RETURN_PUSH_PX - 1)
                                };
                                self.return_edge = Some(edge);
                                self.return_edge_accum = credit;
                                self.return_run_since = Some(std::time::Instant::now());
                            }
                            // Sustained-pressure gate (see return_hold):
                            // the run must ALSO have lasted the configured
                            // window. A reposition pull-back crosses the
                            // entry inset in a few fast events; a
                            // deliberate shove back out keeps pressing.
                            let held = self.return_hold.is_zero()
                                || self
                                    .return_run_since
                                    .is_some_and(|since| since.elapsed() >= self.return_hold);
                            let grace = self.in_handoff_grace();
                            // Armed drives return on the shallow threshold;
                            // an UNARMED drive on a non-entry edge keeps the
                            // deep escape-hatch budget instead, so the tail
                            // of the fling that carried the cursor across
                            // the peer can never snap control home. Reaching
                            // this edge at all means the cursor already
                            // travelled inward, so a real shove still gets
                            // home in a handful of events.
                            let threshold = if self.return_armed {
                                RETURN_EDGE_PX
                            } else {
                                RETURN_PUSH_PX
                            };
                            if self.return_edge_accum >= threshold && held && !grace {
                                // Park at the edge with the roamed height
                                // (mapped vertical, saved edge x): a return
                                // never lands mid-screen, nor teleports
                                // back to the stale exit height. Snapshot
                                // the Schmitt state BEFORE restore clears
                                // it (see the ReturnHome docs).
                                let entry_edge = self.entry_edge;
                                let armed = self.return_armed;
                                // restore_local_at_edge lands mirrored (see
                                // the fn) and arms the refractory on the
                                // LOCAL landing edge; ReturnHome.edge keeps
                                // the REMOTE overflow edge for telemetry.
                                let _ = self.restore_local_at_edge(target, edge);
                                return RoutedEvent::ReturnHome {
                                    from,
                                    edge,
                                    entry_edge,
                                    armed,
                                };
                            }
                            self.cursor_x = next_x.clamp(0, i64::from(remote.width) - 1) as u32;
                            self.cursor_y = next_y.clamp(0, i64::from(remote.height) - 1) as u32;
                            return RoutedEvent::Forward { target, event };
                        }
                        if faces_home {
                            // Escape hatch (see RETURN_PUSH_PX): sustained
                            // home-ward shove from a parked, unarmed cursor
                            // accumulates to a return. A deliberate escape
                            // crosses in a few events; jitter alternates
                            // with inside movement (reset above) and can
                            // never save up.
                            let overflow = match edge {
                                Edge::Left => -next_x,
                                Edge::Right => next_x - (i64::from(remote.width) - 1),
                                Edge::Top => -next_y,
                                Edge::Bottom => next_y - (i64::from(remote.height) - 1),
                            };
                            self.return_accum += overflow.max(0);
                            if self.return_accum >= RETURN_PUSH_PX && !self.in_handoff_grace() {
                                let entry_edge = self.entry_edge;
                                let armed = self.return_armed;
                                let _ = self.restore_local_at_edge(target, edge);
                                return RoutedEvent::ReturnHome {
                                    from,
                                    edge,
                                    entry_edge,
                                    armed,
                                };
                            }
                        } else {
                            self.return_accum = 0;
                            self.return_edge = None;
                            self.return_edge_accum = 0;
                            self.return_run_since = None;
                        }
                        // Any other edge (or the still-disarmed entry):
                        // stop at the border and keep driving. Local
                        // overflow never auto-chains a third hop; the peer
                        // routes onwards by request.
                        self.cursor_x = next_x.clamp(0, i64::from(remote.width) - 1) as u32;
                        self.cursor_y = next_y.clamp(0, i64::from(remote.height) - 1) as u32;
                    }
                }
            }
            return RoutedEvent::Forward { target, event };
        }

        let InputEvent::MouseMove { dx, dy } = event else {
            return RoutedEvent::Local(event);
        };
        let screen = self
            .layout
            .screen(self.current_screen)
            .expect("EdgeRouter invariant: current screen exists");
        let next_x = self.cursor_x as i64 + i64::from(dx);
        let next_y = self.cursor_y as i64 + i64::from(dy);
        let (edge, overflow) = if next_x < 0 {
            (Some(Edge::Left), -next_x)
        } else if next_x >= i64::from(screen.width) {
            (Some(Edge::Right), next_x - i64::from(screen.width - 1))
        } else if next_y < 0 {
            (Some(Edge::Top), -next_y)
        } else if next_y >= i64::from(screen.height) {
            (Some(Edge::Bottom), next_y - i64::from(screen.height - 1))
        } else {
            (None, 0)
        };

        let Some(edge) = edge else {
            self.cursor_x = next_x as u32;
            self.cursor_y = next_y as u32;
            self.local_cursor_x = self.cursor_x;
            self.local_cursor_y = self.cursor_y;
            // Back inside: any outward run restarts from zero, so drift
            // and jitter can never save up for a phantom crossing.
            // Sliding along the border itself (dx=0 while already at
            // x=0 or width-1) is diagonal edge pressure, not inward
            // retreat, and keeps the push run alive.
            if self.push_edge.is_none_or(|edge| {
                distance_from_edge(
                    edge,
                    self.cursor_x,
                    self.cursor_y,
                    screen.width,
                    screen.height,
                ) > 2
            }) {
                self.push_edge = None;
                self.push_accum = 0;
            }
            // A pull comfortably back inside lifts the post-return
            // refractory: the next deliberate push out may cross again.
            if let Some(suppressed) = self.post_return_edge {
                if distance_from_edge(
                    suppressed,
                    self.cursor_x,
                    self.cursor_y,
                    screen.width,
                    screen.height,
                ) >= POST_RETURN_CLEAR_PX
                {
                    self.post_return_edge = None;
                    self.post_return_at = None;
                }
            }
            // Comfortably inside (beyond push range of every crossable
            // edge) lifts the fresh-entry gate: the next deliberate
            // outward run may cross.
            if !self.near_crossing_edge(EDGE_PUSH_PX as u32) {
                self.startup_gate = false;
            }
            return RoutedEvent::Local(event);
        };
        // Locked screens never open a handoff: clamp like an unlinked edge
        // so local window controls stay reachable.
        if self.locked {
            self.push_edge = None;
            self.push_accum = 0;
            return self.clamp_to_edge(
                next_x,
                next_y,
                screen.width,
                screen.height,
                ClampReason::Locked,
            );
        }
        let Some(target) = self.crossing_target(self.current_screen, edge) else {
            self.push_edge = None;
            self.push_accum = 0;
            return self.clamp_to_edge(
                next_x,
                next_y,
                screen.width,
                screen.height,
                ClampReason::NoTarget,
            );
        };
        // Fresh-entry gate (see the field): a controller seeded at the
        // edge clamps until the cursor has come inside once. Resting
        // noise at the boundary can never open the first crossing.
        if self.startup_gate {
            self.push_edge = None;
            self.push_accum = 0;
            return self.clamp_to_edge(
                next_x,
                next_y,
                screen.width,
                screen.height,
                ClampReason::StartupGate,
            );
        }
        // Post-return refractory (see the field): the edge a return just
        // came home through clamps until the cursor pulls back inside OR
        // the short duration gate expires — a deliberate second drag
        // crosses immediately, while the tail of the shove that just came
        // home still cannot bounce the drive.
        if self.post_return_edge == Some(edge) && self.post_return_holds() {
            self.push_edge = None;
            self.push_accum = 0;
            return self.clamp_to_edge(
                next_x,
                next_y,
                screen.width,
                screen.height,
                ClampReason::PostReturn,
            );
        }
        // Push-through (Deskflow jump-zone + switch-delay spirit): one
        // stray delta never crosses. The outward run on THIS edge must
        // accumulate EDGE_PUSH_PX before the Handoff fires; a firm push
        // gets there in a couple of events, resting noise never does.
        // A fresh truth resync (see resync_if_local) already restarted
        // the run, so only genuinely sustained pressure opens the edge.
        //
        // Single-event credit cap (phantom-exit fix): a run that starts
        // far inside can credit at most EDGE_PUSH_PX-1 per event, so a
        // crossing from mid-screen always spans at least two events. A
        // burst-folded fling can carry hundreds of px in ONE event and
        // overflow from the middle while the visible cursor never
        // touched the edge; a held push streams events at 100s/sec, so
        // the second event lands milliseconds later and genuine held
        // crossings stay instant. Pushes that start AT the border keep
        // full credit and still cross in one event.
        let near = distance_from_edge(
            edge,
            self.cursor_x,
            self.cursor_y,
            screen.width,
            screen.height,
        ) <= PHANTOM_START_GUARD_PX;
        let credit = if near {
            overflow
        } else {
            overflow.min(EDGE_PUSH_PX - 1)
        };
        if self.push_edge == Some(edge) {
            self.push_accum += credit;
        } else {
            self.push_edge = Some(edge);
            self.push_accum = credit;
        }
        if self.push_accum < EDGE_PUSH_PX {
            return self.clamp_to_edge(
                next_x,
                next_y,
                screen.width,
                screen.height,
                ClampReason::PushBudget,
            );
        }
        self.push_edge = None;
        self.push_accum = 0;
        self.post_return_edge = None;
        self.post_return_at = None;
        let target_screen = self
            .layout
            .screen(target)
            .expect("EdgeRouter invariant: neighbor exists");
        let along = match edge {
            Edge::Left | Edge::Right => self.cursor_y,
            Edge::Top | Edge::Bottom => self.cursor_x,
        };
        let source_span = match edge {
            Edge::Left | Edge::Right => screen.height,
            Edge::Top | Edge::Bottom => screen.width,
        };
        let target_span = match edge {
            Edge::Left | Edge::Right => target_screen.height,
            Edge::Top | Edge::Bottom => target_screen.width,
        };
        let mapped = map_coordinate(along, source_span, target_span);
        // Same entry discipline as the stateful exit above (see
        // DoubleEdgeStyle): Mirror inverts the exit.
        let entry = self.double_style.entry_for_exit(edge);
        // Overshoot entry (Deskflow model): the WIRE point is the peer's
        // edge pixel; the router's virtual cursor sits at the landing
        // inset derived from this crossing's overshoot; the remainder
        // delta (capped at the landing inset) carries the receiver from
        // wire to landing — sender-virtual == receiver-tracked exactly,
        // and a gentle touch lands ON the edge pixel instead of 96px
        // inside it (which receivers then snapped back to the edge,
        // recreating the divergence). Legacy peers (negotiated off) keep
        // the fixed ENTRY_INSET_PX wirepoint + full-overflow remainder.
        let (target_x, target_y, virtual_x, virtual_y, remainder_px) = if self.overshoot_entry {
            let landing = overshoot_entry_inset(overflow);
            let wire = entry_target_coords(entry.opposite(), target_screen, mapped, 0);
            let virt = entry_target_coords(entry.opposite(), target_screen, mapped, landing);
            let rem = overflow.min(i64::from(landing));
            (wire.0, wire.1, virt.0, virt.1, rem)
        } else {
            let point =
                entry_target_coords(entry.opposite(), target_screen, mapped, ENTRY_INSET_PX);
            (point.0, point.1, point.0, point.1, overflow)
        };
        let from = self.current_screen;
        if from == self.local_screen {
            self.local_cursor_x = self.cursor_x;
            self.local_cursor_y = self.cursor_y;
        }
        self.current_screen = target;
        self.cursor_x = virtual_x;
        self.cursor_y = virtual_y;
        self.active_remote = Some(target);
        // Arm the Schmitt trigger: the remote entry edge follows the
        // double-edge discipline (Mirror inverts the exit), and it starts
        // disarmed (see route()).
        self.entry_edge = Some(entry);
        self.return_armed = false;
        self.return_accum = 0;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        // Stamp the crossing so the post-handoff grace (see handoff_grace)
        // covers this drive's opening: the entry lands one inset inside
        // the edge, and the physical mouse must come back to the desk.
        self.handoff_at = Some(std::time::Instant::now());
        // Preserve the overshoot as a relative event. The receiver can use
        // the handoff coordinates to establish its own logical pointer and
        // then apply this small remainder. (Overshoot-entry mode: the
        // remainder is capped at the landing inset — see above.)
        let remainder = match edge {
            Edge::Left => InputEvent::MouseMove {
                dx: -saturating_i32(remainder_px),
                dy: 0,
            },
            Edge::Right => InputEvent::MouseMove {
                dx: saturating_i32(remainder_px),
                dy: 0,
            },
            Edge::Top => InputEvent::MouseMove {
                dx: 0,
                dy: -saturating_i32(remainder_px),
            },
            Edge::Bottom => InputEvent::MouseMove {
                dx: 0,
                dy: saturating_i32(remainder_px),
            },
        };
        RoutedEvent::Handoff {
            from,
            target,
            edge,
            target_x,
            target_y,
            event: remainder,
        }
    }

    /// Whether the post-return refractory still blocks its edge: true only
    /// inside the short window after a return (see
    /// [`POST_RETURN_HOLD_MS`]). The distance rule lifts the gate entirely
    /// once the cursor comes properly back inside, so this only ever
    /// holds while the cursor is still sitting on the landing edge.
    fn post_return_holds(&self) -> bool {
        self.post_return_at
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(POST_RETURN_HOLD_MS))
    }

    /// Clamp an out-of-bounds motion back inside the current screen and
    /// report the surviving remainder as a local event (unlinked edges and
    /// the screen lock behave identically: the cursor stops, nothing
    /// crosses). Records the reason (see [`ClampReason`]) for the
    /// daemon's rate-limited stuck-edge telemetry.
    fn clamp_to_edge(
        &mut self,
        next_x: i64,
        next_y: i64,
        width: u32,
        height: u32,
        reason: ClampReason,
    ) -> RoutedEvent {
        let previous_x = self.cursor_x;
        let previous_y = self.cursor_y;
        let clamped_x = next_x.clamp(0, i64::from(width - 1));
        let clamped_y = next_y.clamp(0, i64::from(height - 1));
        self.cursor_x = clamped_x as u32;
        self.cursor_y = clamped_y as u32;
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        // Overflow of THIS step past the attempted edge: how far past
        // the border the step tried to go (0 when it merely approached).
        // The stuck-edge line shows how hard the user pushes into a
        // clamp that never opens.
        let edge = edge_for_overflow(next_x, next_y, width, height).unwrap_or(Edge::Left);
        let overflow_px = match edge {
            Edge::Left => (-next_x).max(0),
            Edge::Right => (next_x - i64::from(width.saturating_sub(1))).max(0),
            Edge::Top => (-next_y).max(0),
            Edge::Bottom => (next_y - i64::from(height.saturating_sub(1))).max(0),
        };
        self.last_clamp = Some(ClampStamp {
            reason,
            edge,
            overflow_px,
            cursor_x: self.cursor_x,
            cursor_y: self.cursor_y,
        });
        RoutedEvent::Local(InputEvent::MouseMove {
            dx: (clamped_x - i64::from(previous_x)).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                as i32,
            dy: (clamped_y - i64::from(previous_y)).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                as i32,
        })
    }

    /// The last silent local clamp, if any (see [`ClampReason`]). The
    /// daemon reports these rate-limited; pure read, never clears.
    pub fn last_clamp(&self) -> Option<ClampStamp> {
        self.last_clamp
    }

    /// Whether the fresh-entry gate currently holds pushes. Reported
    /// beside clamp lines so a StartupGate clamp reads as expected
    /// first-push behavior rather than a wedge.
    pub fn startup_gate_held(&self) -> bool {
        self.startup_gate
    }

    /// The last truth re-pin that restarted an active push run, if any.
    /// Pure read, never clears.
    pub fn last_resync_reset(&self) -> Option<ResyncReset> {
        self.last_resync_reset
    }

    pub fn return_to_local(&mut self, from: ScreenId, x: u32, y: u32) -> Result<(), String> {
        if self.active_remote != Some(from) {
            return Err(format!(
                "cannot return control from {:?}; active remote is {:?}",
                from, self.active_remote
            ));
        }
        let local = self.local_screen;
        let screen = self
            .layout
            .screen(local)
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        self.current_screen = local;
        self.cursor_x = x.min(screen.width - 1);
        self.cursor_y = y.min(screen.height - 1);
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        self.active_remote = None;
        self.entry_edge = None;
        self.return_armed = false;
        self.push_edge = None;
        self.push_accum = 0;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        Ok(())
    }

    /// Edge-pinned variant of [`Self::restore_local`] for ReturnHome: land
    /// INSIDE the home edge (crossing axis at the return inset, along
    /// axis mapped proportionally) instead of the stale pre-exit pixel.
    /// In Double Mirror the home edge is the MIRROR of the peer edge the
    /// drive left through (out the peer's left comes home through the
    /// local right, and vice versa) — exactly like entry mapping in
    /// reverse, so the cursor travels edge to edge instead of landing
    /// back at the old exit pixel. Single mode uses the same facing-edge
    /// landing for horizontal returns (the peer edge that faces home is
    /// opposite the local edge that faces the peer). A fling exit saves
    /// mid-screen, so the plain restore
    /// can land mid-screen — and a mid-screen landing both reads as a
    /// teleport and defeats the post-return refractory (it clears on the
    /// first inside event). Also arms the refractory on the landing
    /// edge (see the field). Shares the state reset.
    pub fn restore_local_at_edge(
        &mut self,
        from: ScreenId,
        edge: Edge,
    ) -> Result<(u32, u32), String> {
        if self.active_remote != Some(from) {
            return Err(format!(
                "cannot restore control from {:?}; active remote is {:?}",
                from, self.active_remote
            ));
        }
        let local = self.local_screen;
        let screen = self
            .layout
            .screen(local)
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        let (width, height) = (screen.width, screen.height);
        let (remote_width, remote_height) = self
            .layout
            .screen(from)
            .map(|remote| (remote.width, remote.height))
            .unwrap_or((width, height));
        // Landing edge: the local edge FACING the peer. Exiting local
        // Right enters the peer's Left, so a return out of the peer's
        // Left must land on the local Right edge (and vice versa). In
        // Double Mirror this is the same mirror rule as entry; Single
        // mode must mirror too, or the return teleports across the
        // local screen to the far edge (the reported single-edge
        // glitch). Vertical edges keep their existing mapping.
        let landing = if matches!(edge, Edge::Left | Edge::Right)
            && (self.edge_mode == EdgeMode::Single || self.double_style == DoubleEdgeStyle::Mirror)
        {
            edge.opposite()
        } else if matches!(edge, Edge::Top | Edge::Bottom)
            && self.layout.neighbor_for_edge(from, edge) == Some(local)
        {
            // Vertical FACING return (the peer sits directly above/below
            // home): exiting the peer's Bottom must land on THIS
            // screen's Top — the edge that faces the peer — not on its
            // Bottom. Non-facing vertical reports (peer beside home)
            // keep the same-edge mapping pinned by the existing tests.
            edge.opposite()
        } else {
            edge
        };
        // Crossing axis pins at the return inset (a return never lands
        // mid-screen); the along axis maps the roamed remote position
        // proportionally, exactly like entry mapping in reverse.
        let (x, y) = match landing {
            Edge::Left => (
                RETURN_INSET_PX,
                map_coordinate(self.cursor_y, remote_height, height),
            ),
            Edge::Right => (
                width.saturating_sub(1).saturating_sub(RETURN_INSET_PX),
                map_coordinate(self.cursor_y, remote_height, height),
            ),
            Edge::Top => (
                map_coordinate(self.cursor_x, remote_width, width),
                RETURN_INSET_PX,
            ),
            Edge::Bottom => (
                map_coordinate(self.cursor_x, remote_width, width),
                height.saturating_sub(1).saturating_sub(RETURN_INSET_PX),
            ),
        };
        self.current_screen = local;
        self.cursor_x = x.min(width.saturating_sub(1));
        self.cursor_y = y.min(height.saturating_sub(1));
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        self.active_remote = None;
        self.entry_edge = None;
        self.return_armed = false;
        self.push_edge = None;
        self.push_accum = 0;
        // Refractory on the LOCAL landing edge (see the field): the held
        // shove that just came home must clamp, or it re-opens the same
        // edge on the same motion and ping-pongs back into the peer.
        self.post_return_edge = Some(landing);
        self.post_return_at = Some(std::time::Instant::now());
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        Ok((self.cursor_x, self.cursor_y))
    }

    /// Land control home after a PEER-initiated return: the peer pushed out
    /// of one of ITS own edges and asked the driver (us) to take control
    /// back. The overflow direction travels on the wire as the signed
    /// remainder of the handoff frame (`dx < 0` for the peer's Left edge,
    /// `dx > 0` for the peer's Right edge, `dy < 0` for Top, `dy > 0` for
    /// Bottom).
    ///
    /// Two properties keep the two return paths (controller-side ReturnHome
    /// and this peer-request path) indistinguishable, which is the mirror
    /// contract:
    /// 1. the landing is computed by the SAME rules as the controller-side
    ///    restore — horizontal returns land on the LOCAL edge OPPOSITE the
    ///    peer edge the drive left through (Double Mirror and Single
    ///    alike);
    /// 2. the landing arms the post-return refractory on the edge the cursor
    ///    now sits at, so the in-flight outward shove clamps at the border
    ///    instead of re-opening the crossing and bouncing the cursor back
    ///    into the peer ("exit Mint's right edge, end back on Mint's left").
    ///
    /// A zero/zero report (a pure key-driven end or an ancient peer with no
    /// remainder) keeps the pre-exit pixel — there is no edge to mirror —
    /// but still arms the refractory on the boundary edge the saved pixel
    /// touches, so the old ping-pong is impossible there as well.
    pub fn return_from_peer_report(
        &mut self,
        from: ScreenId,
        report: (i32, i32),
    ) -> Result<(u32, u32), String> {
        if self.active_remote != Some(from) {
            return Err(format!(
                "cannot return control from {:?}; active remote is {:?}",
                from, self.active_remote
            ));
        }
        let edge = if report.0 != 0 {
            Some(if report.0 < 0 {
                Edge::Left
            } else {
                Edge::Right
            })
        } else if report.1 != 0 {
            Some(if report.1 < 0 {
                Edge::Top
            } else {
                Edge::Bottom
            })
        } else {
            None
        };
        if let Some(edge) = edge {
            return self.restore_local_at_edge(from, edge);
        }
        let (home_x, home_y) = self.local_cursor_position();
        self.return_to_local(from, home_x, home_y)?;
        let screen = self
            .layout
            .screen(self.local_screen)
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        let nearest = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
            .into_iter()
            .filter_map(|edge| {
                let distance = distance_from_edge(
                    edge,
                    self.cursor_x,
                    self.cursor_y,
                    screen.width,
                    screen.height,
                );
                (distance <= EDGE_PUSH_PX as u32 * 4).then_some((edge, distance))
            })
            .min_by_key(|(_, distance)| *distance)
            .map(|(edge, _)| edge);
        if let Some(landing) = nearest {
            self.post_return_edge = Some(landing);
            self.post_return_at = Some(std::time::Instant::now());
        }
        Ok((self.cursor_x, self.cursor_y))
    }

    /// Return control to the local screen using the position saved immediately
    /// before the active remote handoff. This is used when a peer disconnects
    /// or cannot be opened, where no trustworthy remote cursor coordinate is
    /// available.
    pub fn restore_local(&mut self, from: ScreenId) -> Result<(u32, u32), String> {
        if self.active_remote != Some(from) {
            return Err(format!(
                "cannot restore control from {:?}; active remote is {:?}",
                from, self.active_remote
            ));
        }
        let local = self.local_screen;
        let screen = self
            .layout
            .screen(local)
            .ok_or_else(|| "local screen is missing from layout".to_string())?;
        // Proportional vertical return: the user roamed the remote screen
        // since exiting, so coming home at the stale exit height reads as
        // a teleport (entries map proportionally; returns must too). The
        // x stays the saved edge pixel — a return never lands mid-screen —
        // while y maps the CURRENT remote height onto the local one,
        // exactly like entry mapping in reverse.
        let remote_height = self
            .layout
            .screen(from)
            .map(|remote| remote.height)
            .unwrap_or(screen.height);
        let mapped_y = map_coordinate(self.cursor_y, remote_height, screen.height);
        self.current_screen = local;
        self.cursor_x = self.local_cursor_x.min(screen.width - 1);
        self.cursor_y = mapped_y.min(screen.height - 1);
        self.local_cursor_x = self.cursor_x;
        self.local_cursor_y = self.cursor_y;
        self.active_remote = None;
        self.entry_edge = None;
        self.return_armed = false;
        self.push_edge = None;
        self.push_accum = 0;
        self.post_return_edge = None;
        self.post_return_at = None;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        Ok((self.cursor_x, self.cursor_y))
    }

    /// Apply a handoff request received from the currently active peer. A
    /// request naming this node's local screen returns control locally; any
    /// other validated screen becomes the next remote target.
    pub fn handoff_to(&mut self, target: ScreenId, x: u32, y: u32) -> Result<bool, String> {
        let target_screen = self
            .layout
            .screen(target)
            .ok_or_else(|| format!("handoff target {:?} is not in the layout", target))?;
        if self.local_screen == target {
            self.current_screen = target;
            self.cursor_x = x.min(target_screen.width - 1);
            self.cursor_y = y.min(target_screen.height - 1);
            self.local_cursor_x = self.cursor_x;
            self.local_cursor_y = self.cursor_y;
            self.active_remote = None;
            self.entry_edge = None;
            self.return_armed = false;
            self.push_edge = None;
            self.push_accum = 0;
            self.post_return_edge = None;
            self.post_return_at = None;
            self.return_edge = None;
            self.return_edge_accum = 0;
            self.return_run_since = None;
            return Ok(false);
        }
        if self.current_screen == self.local_screen {
            self.local_cursor_x = self.cursor_x;
            self.local_cursor_y = self.cursor_y;
        }
        self.current_screen = target;
        self.cursor_x = x.min(target_screen.width - 1);
        self.cursor_y = y.min(target_screen.height - 1);
        self.active_remote = Some(target);
        // Peer-placed drive: no entry edge is known, so arm the return —
        // any sustained home-facing shove comes home (see RETURN_EDGE_PX);
        // anything else clamps. Brushes can never fire it.
        self.entry_edge = None;
        self.return_armed = true;
        self.return_edge = None;
        self.return_edge_accum = 0;
        self.return_run_since = None;
        self.post_return_edge = None;
        self.post_return_at = None;
        // Peer-placed drive (see above): no entry shove of our own
        // happened, so the post-handoff grace gets its window from here
        // — the peer is free to place us anywhere, including next to the
        // home-facing edge.
        self.handoff_at = Some(std::time::Instant::now());
        Ok(true)
    }
}

/// Inward settle distance that arms the entry edge for return (px). Below
/// this, post-entry jitter and fling tails can never fire a return; above
/// it, one deliberate push back out comes home. Deliberately generous:
/// a twitchy threshold (12px) armed on the entry shove itself, so every
/// corrective pullback instantly killed the drive and humans could never
/// hold a crossing — each micro-correction re-warped the cursor to the
/// edge, which reads as "pinned". A firm deliberate roam exceeds 48px in
/// one gesture; resting trackpad noise never reaches it.
const SETTLE_PX: u32 = 16;

/// How far back inside from a suppressed edge the cursor must travel to
/// lift the post-return refractory (see the field): a pull-back-then-push
/// recrosses at once, while the held shove that just came home keeps
/// clamping. Past the 32px entry inset with margin, so a return landing
/// (near the edge by construction) always engages it first.
const POST_RETURN_CLEAR_PX: u32 = 24;

/// Return landing inset (px inside the returned-through edge): mirrors
/// the service-side park step, so the warped OS cursor and the router
/// agree and the post-return refractory always engages (a return
/// landing is near-edge by construction, never mid-screen).
const RETURN_INSET_PX: u32 = 8;

/// How long a return's landing edge keeps its refractory (ms). The
/// refractory exists to stop ONE held shove bouncing the drive back and
/// forth: the physical mouse is still travelling outward when control
/// comes home, so an instant re-cross would re-open the edge on the
/// same motion and the user would never see home. Deskflow solves the
/// same problem with a switch delay; ours is the duration gate below
/// plus the distance rule (POST_RETURN_CLEAR_PX), whichever lifts
/// first. A short window keeps deliberate re-crossing sub-second (drag
/// out, wait a beat, drag again) instead of demanding a full pull-back
/// to the middle of the screen first.
const POST_RETURN_HOLD_MS: u64 = 90;

/// Sustained outward pressure (px of accumulated edge overflow) required
/// to OPEN a crossing. Deskflow's half of this is the jump zone (the
/// cursor must truly be at the edge, not near it); the other half is its
/// switch delay / double-tap (a stray event never crosses). Ours: the
/// daemon re-pins the virtual cursor to the OS pointer so "near" can
/// never read as "at", and overflow must accumulate to this depth on one
/// edge streak before a Handoff fires. One firm push crosses instantly
/// (even a quick 9-15px flick, the natural edge gesture); resting noise,
/// single stray deltas and fling tails pin at the border.
/// The streak resets the moment motion comes back inside or changes
/// edge, so drift can never save up for a phantom crossing.
pub const EDGE_PUSH_PX: i64 = 4;
/// How close (px from the exit edge) a crossing run must start for full
/// single-event credit (see route()): pushes that begin at the border
/// cross in one event, while a run starting further inside credits at
/// most EDGE_PUSH_PX-1 per event — so a burst-folded fling from
/// mid-screen pins at the border first and crosses on the next
/// sustained push instead of phantom-exiting on one giant delta.
pub const PHANTOM_START_GUARD_PX: u32 = 24;
/// Legacy handoff landing inset (px inside the peer edge) AND the cap
/// for overshoot-derived landings (see overshoot_entry_inset). The old
/// fixed-96 landing existed to stop ping-pong (peer instantly hopping
/// home), but receivers snap entries onto the edge pixel anyway, which
/// silently deleted the buffer and made exits fire ~96 px early. The
/// overshoot model (default) lands at edge + overshoot instead — the
/// same anti-bounce job, done by construction (virtual == visible) plus
/// the entry-edge Schmitt/grace gates. This constant remains the legacy
/// wirepoint depth and the overshoot cap.
pub const ENTRY_INSET_PX: u32 = 96;

/// Handoff landing coords for a crossing edge: the along-axis maps
/// proportionally, the crossing axis insets inside (see ENTRY_INSET_PX).
fn entry_target_coords(edge: Edge, target_screen: &Screen, mapped: u32, inset: u32) -> (u32, u32) {
    match edge {
        Edge::Left => (
            target_screen.width.saturating_sub(1).saturating_sub(inset),
            mapped,
        ),
        Edge::Right => (inset.min(target_screen.width.saturating_sub(1)), mapped),
        Edge::Top => (
            mapped,
            target_screen.height.saturating_sub(1).saturating_sub(inset),
        ),
        Edge::Bottom => (mapped, inset.min(target_screen.height.saturating_sub(1))),
    }
}

/// Deskflow overshoot entry inset: the landing depth inside the peer
/// edge for a crossing whose final event overshot the last pixel by
/// `overflow` px. Gentle touch (overflow 1) lands ON the edge pixel;
/// a fling lands deeper (momentum preserved), capped at the legacy
/// ENTRY_INSET_PX. Pure for tests. The wire point is always the edge
/// pixel itself (inset 0); the remainder delta carries the receiver
/// from the wire point to this landing, so sender-virtual ==
/// receiver-tracked exactly (the old fixed-96 wirepoint deleted by the
/// receiver's edge snap was the "exit fires before the edge" divergence).
pub fn overshoot_entry_inset(overflow: i64) -> u32 {
    (overflow - 1).clamp(0, i64::from(ENTRY_INSET_PX)) as u32
}
/// Sustained home-ward pressure (px of net edge overflow) that returns an
/// UNARMED drive. Entry parks disarmed so post-entry jitter and fling
/// tails pin instead of snapping back — but a parked cursor whose owner
/// shoves home-ward must get out: every escape attempt would otherwise
/// clamp forever and the drive wedges with the cursor visible (the whole
/// freeze class). Net accumulation (not a streak): jitter self-cancels
/// across inside/outside alternation, while a deliberate shove crosses
/// the threshold in a few events. Armed returns use the shallower
/// RETURN_EDGE_PX streak instead; this only adds the escape hatch the
/// disarmed state was missing.
pub const RETURN_PUSH_PX: i64 = 32;

/// Armed-return brush guard (px of same-edge overflow streak): an ARMED
/// drive returns only once outward pressure on the home-facing edge
/// accumulates to this depth. Entries land 32px inside the edge, so
/// early roaming happens beside it — a 1px rule would turn every roam
/// into a snap-back cycle (push, cross, brush, die, re-push: the
/// sticky-entry feel). Brushes pin at the border and keep driving; one
/// deliberate shove (or a slow sustained push, which saves up across
/// events) comes home. Inside movement or an edge switch restarts the
/// streak, so oscillation can never save up for a phantom return. Unarmed
/// drives keep the deeper RETURN_PUSH_PX escape hatch instead. Raised
/// past the old 12px: virtual-ahead drift (sensitivity, ballistics lag
/// on the driven side) could hold 12px of phantom overflow for the
/// whole hold window and return while the visible cursor was still a
/// little short of the edge. A deliberate home shove is hundreds of px
/// and trips 20px in the first events, so genuine returns feel
/// identical — only phantom drift stops coming home.
const RETURN_EDGE_PX: i64 = 10;

/// A truth re-pin that moves the cursor further than this keeps the
/// position but restarts the push run (the old position was phantom);
/// anything smaller is rounding noise on an agreeing cursor and keeps
/// the run accumulating.
const RESYNC_DIVERGE_PX: u32 = 4;

/// Overflow of one motion step past a screen edge (the Deskflow
/// jump-zone primitive both crossing paths share): None while the step
/// stays inside, else the edge and how far past it the step lands. The
/// stateful router and the stateless receiver hop use the same math so a
/// crossing costs identical sustained pressure in both directions.
pub fn edge_overflow(
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    dx: i32,
    dy: i32,
) -> Option<(Edge, i64)> {
    let next_x = i64::from(x) + i64::from(dx);
    let next_y = i64::from(y) + i64::from(dy);
    if next_x < 0 {
        Some((Edge::Left, -next_x))
    } else if next_x >= i64::from(width) {
        Some((Edge::Right, next_x - i64::from(width.saturating_sub(1))))
    } else if next_y < 0 {
        Some((Edge::Top, -next_y))
    } else if next_y >= i64::from(height) {
        Some((Edge::Bottom, next_y - i64::from(height.saturating_sub(1))))
    } else {
        None
    }
}

/// Clamp one motion step into a screen: the receiver's tracked cursor is
/// always a real addressable pixel, never past an edge and never wrapped
/// by an `i64` -> `u32` cast. Fast flings pin at the border (they do not
/// stop mid-screen and do not wrap to the opposite side), which is the
/// point the absolute placement then puts the visible cursor on.
pub fn clamp_step(width: u32, height: u32, x: u32, y: u32, dx: i32, dy: i32) -> (u32, u32) {
    let max_x = i64::from(width.saturating_sub(1));
    let max_y = i64::from(height.saturating_sub(1));
    (
        (i64::from(x) + i64::from(dx)).clamp(0, max_x) as u32,
        (i64::from(y) + i64::from(dy)).clamp(0, max_y) as u32,
    )
}

/// Pixels between a cursor position and one screen edge (inward distance).
fn distance_from_edge(edge: Edge, x: u32, y: u32, width: u32, height: u32) -> u32 {
    match edge {
        Edge::Left => x,
        Edge::Right => width.saturating_sub(1).saturating_sub(x),
        Edge::Top => y,
        Edge::Bottom => height.saturating_sub(1).saturating_sub(y),
    }
}

fn map_coordinate(value: u32, source_span: u32, target_span: u32) -> u32 {
    if source_span <= 1 || target_span <= 1 {
        return 0;
    }
    // Deskflow pixel-centre fraction: (v + 0.5) / source_span mapped
    // proportionally, truncating. Identity for equal spans (v + 0.5
    // truncates back to v) and exact at both ends, unlike the old
    // endpoint-scaled form which biased landings by up to a pixel.
    let v = u64::from(value.min(source_span - 1));
    let mapped = ((2 * v + 1) * u64::from(target_span)) / (2 * u64::from(source_span));
    (mapped as u32).min(target_span - 1)
}

fn saturating_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Which edge one out-of-bounds step attempted (None while inside).
/// Shared by the local clamp telemetry and the crossing math so the
/// stuck-edge line names the same edge the router considered.
fn edge_for_overflow(next_x: i64, next_y: i64, width: u32, height: u32) -> Option<Edge> {
    if next_x < 0 {
        Some(Edge::Left)
    } else if next_x >= i64::from(width) {
        Some(Edge::Right)
    } else if next_y < 0 {
        Some(Edge::Top)
    } else if next_y >= i64::from(height) {
        Some(Edge::Bottom)
    } else {
        None
    }
}

fn display_name(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        fallback.into()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32, name: &str, x: i32, y: i32) -> Screen {
        Screen {
            id: ScreenId(id),
            name: name.into(),
            x,
            y,
            width: 1920,
            height: 1080,
            peer_fingerprint: None,
        }
    }

    #[test]
    fn multi_node_right_edge_wraps_to_first_on_the_row() {
        let layout = Layout {
            screens: vec![
                screen(1, "a", 0, 0),
                screen(2, "b", 1, 0),
                screen(3, "c", 2, 0),
            ],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Right),
            Some(ScreenId(1))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(1), Edge::Left),
            Some(ScreenId(3))
        );
        // Two-device links must never wrap.
        let two = Layout {
            screens: vec![screen(1, "a", 0, 0), screen(2, "b", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        assert_eq!(two.neighbor_for_edge(ScreenId(2), Edge::Right), None);
    }

    #[test]
    fn finds_grid_neighbors() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        assert_eq!(layout.validate(), Ok(()));
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(1), Edge::Right),
            Some(ScreenId(2))
        );
        assert_eq!(layout.neighbor_for_edge(ScreenId(1), Edge::Left), None);
    }

    fn spatial_2x2() -> Layout {
        Layout {
            screens: vec![
                screen(1, "tl", 0, 0),
                screen(2, "tr", 1, 0),
                screen(3, "bl", 0, 1),
                screen(4, "br", 1, 1),
            ],
            self_screen: Some(ScreenId(3)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        }
    }

    #[test]
    fn monitor_rect_maps_signed_virtual_points() {
        let rects = [
            MonitorRect {
                origin_x: -1920,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorRect {
                origin_x: 0,
                origin_y: -1080,
                width: 1920,
                height: 1080,
            },
            MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        assert_eq!(
            containing_monitor(&rects, -5, 100).map(|m| m.origin_x),
            Some(-1920)
        );
        assert_eq!(
            containing_monitor(&rects, 100, -5).map(|m| m.origin_y),
            Some(-1080)
        );
        assert_eq!(containing_monitor(&rects, 5000, 100), None);
        let top = containing_monitor(&rects, 100, -5).unwrap();
        assert_eq!(top.local_point(100, -5), Some((100, 1075)));
        assert_eq!(top.virtual_point(100, 1075), (100, -5));
    }

    #[test]
    fn spatial_grid_finds_all_four_neighbours() {
        let layout = spatial_2x2();
        // This PC is bottom-left (3): 1 above, 4 right.
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Top),
            Some(ScreenId(1))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Right),
            Some(ScreenId(4))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(1), Edge::Bottom),
            Some(ScreenId(3))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(2), Edge::Bottom),
            Some(ScreenId(4))
        );
    }

    #[test]
    fn axis_toggles_gate_their_directions_only() {
        let mut layout = spatial_2x2();
        layout.vertical_edges = false;
        assert_eq!(layout.neighbor_for_edge(ScreenId(3), Edge::Top), None);
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Right),
            Some(ScreenId(4))
        );
        let mut layout = spatial_2x2();
        layout.horizontal_edges = false;
        assert_eq!(layout.neighbor_for_edge(ScreenId(3), Edge::Right), None);
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Top),
            Some(ScreenId(1))
        );
    }

    #[test]
    fn outer_edges_wrap_by_row_and_column_until_disabled() {
        let layout = spatial_2x2();
        // Right edge of 2 (top-right) wraps to the left edge of 1;
        // right edge of 4 wraps to the left edge of 3. Same on columns:
        // bottom of 3 wraps to the top of 1, top of 2 wraps to 4.
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(2), Edge::Right),
            Some(ScreenId(1))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(4), Edge::Right),
            Some(ScreenId(3))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(3), Edge::Bottom),
            Some(ScreenId(1))
        );
        assert_eq!(
            layout.neighbor_for_edge(ScreenId(2), Edge::Top),
            Some(ScreenId(4))
        );
        let mut clamped = spatial_2x2();
        clamped.wrap_edges = false;
        assert_eq!(clamped.neighbor_for_edge(ScreenId(2), Edge::Right), None);
        assert_eq!(clamped.neighbor_for_edge(ScreenId(3), Edge::Bottom), None);
        // Facing neighbours still cross with wrap off.
        assert_eq!(
            clamped.neighbor_for_edge(ScreenId(3), Edge::Top),
            Some(ScreenId(1))
        );
    }

    #[test]
    fn facing_vertical_return_lands_on_the_facing_edge() {
        // Self at bottom-left (0,1), peer directly above at (0,0).
        let mut peer = screen(2, "above", 0, 0);
        peer.peer_fingerprint = Some("ab".repeat(32));
        let layout = Layout {
            screens: vec![screen(1, "me", 0, 1), peer],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(960, 12).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 0, dy: -5000 });
        let remote = router.active_remote().expect("drive must be active");
        let _ = router.route(InputEvent::MouseMove { dx: 0, dy: -300 });
        // Peer exits ITS bottom (toward home): the return must land on
        // THIS screen's TOP edge (the facing edge), not its bottom.
        let landed = router.return_from_peer_report(remote, (0, 5)).unwrap();
        assert_eq!(landed.1, RETURN_INSET_PX);
        assert_eq!(router.post_return_edge, Some(Edge::Top));
    }

    #[test]
    fn rejects_duplicate_positions_and_missing_self() {
        let duplicate = Layout {
            screens: vec![screen(1, "one", 0, 0), screen(2, "two", 0, 0)],
            self_screen: None,
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        assert!(duplicate.validate().is_err());

        let missing_self = Layout {
            screens: vec![screen(1, "one", 0, 0)],
            self_screen: Some(ScreenId(9)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        assert!(missing_self.validate().is_err());
    }

    #[test]
    fn edge_router_maps_handoff_between_different_sizes() {
        let mut right = screen(2, "right", 1, 0);
        right.width = 1280;
        right.height = 720;
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), right],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        // Crossing runs start at the border (see PHANTOM_START_GUARD_PX):
        // pre-position at the exit edge, then push.
        router.place_local_cursor(1900, 540).unwrap();
        let result = router.route(InputEvent::MouseMove { dx: 1000, dy: 0 });
        // Overshoot entry: the WIRE point is the peer's edge pixel (0);
        // the router's virtual cursor sits at the landing inset (96 for
        // this hard fling, capped), and the remainder carries the
        // receiver from wire to landing.
        assert!(matches!(
            result,
            RoutedEvent::Handoff {
                from: ScreenId(1),
                target: ScreenId(2),
                edge: Edge::Right,
                target_x: 0,
                ..
            }
        ));
        assert_eq!(router.cursor_position(), (96, 360));
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
        assert!(matches!(
            router.route(InputEvent::Key(crate::KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            })),
            RoutedEvent::Forward {
                target: ScreenId(2),
                ..
            }
        ));
        router.return_to_local(ScreenId(2), 10, 20).unwrap();
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (10, 20));
    }

    #[test]
    fn overshoot_entry_inset_formula() {
        // overflow = px beyond the last pixel (see edge_overflow).
        assert_eq!(overshoot_entry_inset(1), 0); // gentle touch: edge pixel
        assert_eq!(overshoot_entry_inset(2), 1);
        assert_eq!(overshoot_entry_inset(8), 7);
        assert_eq!(overshoot_entry_inset(9), 8);
        assert_eq!(overshoot_entry_inset(97), 96);
        assert_eq!(overshoot_entry_inset(500), 96); // capped (legacy depth)
        assert_eq!(overshoot_entry_inset(0), 0);
        assert_eq!(overshoot_entry_inset(-5), 0);
    }

    #[test]
    fn overshoot_entry_composes_wire_remainder_and_virtual() {
        // Gentle sustained push: place at the border, push 9px past it.
        // overflow = 9 → landing inset 8, wire = edge pixel (0),
        // remainder = 8 (receiver: 0 + 8 = 8 == router virtual).
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(1919, 540).unwrap();
        let result = router.route(InputEvent::MouseMove { dx: 9, dy: 0 });
        match result {
            RoutedEvent::Handoff {
                target_x,
                target_y,
                event: InputEvent::MouseMove { dx, dy },
                ..
            } => {
                assert_eq!((target_x, target_y), (0, 540));
                assert_eq!((dx, dy), (8, 0));
            }
            other => panic!("expected handoff, got {other:?}"),
        }
        assert_eq!(router.cursor_position(), (8, 540));
        // Virtual == wire + remainder, the exactness invariant.
        let (vx, vy) = router.cursor_position();
        assert_eq!((vx, vy), (0 + 8, 540));
    }

    #[test]
    fn legacy_entry_mode_keeps_fixed_inset_wirepoint() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_overshoot_entry(false);
        router.place_local_cursor(1919, 540).unwrap();
        let result = router.route(InputEvent::MouseMove { dx: 9, dy: 0 });
        match result {
            RoutedEvent::Handoff {
                target_x,
                event: InputEvent::MouseMove { dx, .. },
                ..
            } => {
                assert_eq!(target_x, ENTRY_INSET_PX);
                assert_eq!(dx, 9); // full overflow remainder, legacy
            }
            other => panic!("expected handoff, got {other:?}"),
        }
        assert_eq!(router.cursor_position(), (ENTRY_INSET_PX, 540));
    }

    #[test]
    fn diagonal_edge_slide_preserves_push_and_unarmed_escape_works_both_edges() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(0, 540).unwrap();
        // Push 2px into Left edge (< EDGE_PUSH_PX=4), then slide
        // vertically along x=0 (dx=0, dy=4), then push 2px more: must
        // cross instead of wiping the run on the vertical slide.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -2, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 0, dy: 4 }),
            RoutedEvent::Local(_)
        ));
        let crossed = router.route(InputEvent::MouseMove { dx: -2, dy: 0 });
        assert!(
            matches!(
                crossed,
                RoutedEvent::Handoff {
                    edge: Edge::Left,
                    target_x: 1919,
                    ..
                }
            ),
            "diagonal push must cross Left into peer Right, got {crossed:?}"
        );
        // Now at peer's Right edge (x=1915 virtual: overflow 5 landed 4px
        // inside, wire was the edge pixel 1919; unarmed) with peer arranged
        // at x=1: an immediate unarmed shove back out Right (>=
        // RETURN_PUSH_PX) must escape home through the entry edge.
        let escaped = router.route(InputEvent::MouseMove { dx: 200, dy: 0 });
        assert!(
            matches!(
                escaped,
                RoutedEvent::ReturnHome {
                    edge: Edge::Right,
                    armed: false,
                    ..
                }
            ),
            "unarmed escape on Right entry edge must return home, got {escaped:?}"
        );
    }

    #[test]
    fn silent_clamps_name_their_gate_for_the_journal() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        // Seeded at the facing edge: the fresh-entry gate holds the
        // very first outward run and the stamp says so.
        router.set_local_cursor_position(1919, 540).unwrap();
        assert!(router.startup_gate_held());
        let result = router.route(InputEvent::MouseMove { dx: 40, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        let stamp = router.last_clamp().expect("gate clamp is reported");
        assert_eq!(stamp.reason, ClampReason::StartupGate);
        assert_eq!(stamp.edge, Edge::Right);
        assert!(stamp.overflow_px > 0);
        // A fresh seed clears the story: no stale gate reports.
        router.place_local_cursor(960, 540).unwrap();
        assert_eq!(router.last_clamp(), None);
        // Ordinary budget accumulation reports PushBudget, not a gate.
        // (dx 1000 overflows the 1920 edge from mid-screen with capped
        // single-event credit, so the run is still saving up.)
        let result = router.route(InputEvent::MouseMove { dx: 1000, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        let stamp = router.last_clamp().expect("budget clamp is reported");
        assert_eq!(stamp.reason, ClampReason::PushBudget);
        assert_eq!(router.last_resync_reset(), None);
    }

    #[test]
    fn truth_resync_correction_is_reported() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(960, 540).unwrap();
        // Start a push run toward the right edge (overflows with capped
        // single-event credit, so the run is still saving up).
        let result = router.route(InputEvent::MouseMove { dx: 1000, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        // A far-away truth pin corrects the run AND records the jump.
        router.resync_if_local(100, 100);
        let reset = router
            .last_resync_reset()
            .expect("run correction is reported");
        assert!(reset.jump_px > RESYNC_DIVERGE_PX);
        assert_eq!((reset.cursor_x, reset.cursor_y), (100, 100));
        // A pin that barely moves records nothing.
        router.place_local_cursor(960, 540).unwrap();
        let result = router.route(InputEvent::MouseMove { dx: 1000, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        router.resync_if_local(1918, 540);
        assert_eq!(router.last_resync_reset(), None);
    }

    #[test]
    fn resync_pullback_corrects_budget_instead_of_wiping_it() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(1918, 540).unwrap();
        // A 3px push toward the facing edge saves 2px of the 4px budget
        // and clamps at the border (no crossing yet).
        let first = router.route(InputEvent::MouseMove { dx: 3, dy: 0 });
        assert!(matches!(first, RoutedEvent::Local(_)));
        // Pointer truth disagrees by 3px, so the routine near-edge resync
        // pulls the tracked cursor back inside. The run owes back those
        // 3px and survives; wiping it here is the gesture that used to
        // need two or three slides.
        router.resync_if_local(1916, 540);
        let second = router.route(InputEvent::MouseMove { dx: 10, dy: 0 });
        assert!(
            matches!(second, RoutedEvent::Handoff { .. }),
            "a sustained push must survive a small truth correction, got {second:?}"
        );
    }

    #[test]
    fn seeded_at_facing_edge_requires_a_fresh_entry_before_crossing() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        // Controller (re)starts with the pointer already parked at the
        // facing edge: resting noise must clamp, never cross.
        router.set_local_cursor_position(1919, 540).unwrap();
        for _ in 0..10 {
            let result = router.route(InputEvent::MouseMove { dx: 4, dy: 0 });
            assert!(matches!(result, RoutedEvent::Local(_)));
        }
        assert_eq!(router.active_remote(), None);
        // Come comfortably inside once: the gate lifts...
        let result = router.route(InputEvent::MouseMove { dx: -400, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        // ...and a deliberate outward run crosses again.
        let mut crossed = false;
        for _ in 0..40 {
            if matches!(
                router.route(InputEvent::MouseMove { dx: 30, dy: 0 }),
                RoutedEvent::Handoff { .. }
            ) {
                crossed = true;
                break;
            }
        }
        assert!(crossed);
    }

    #[test]
    fn park_inside_retry_crosses_without_wiggling_first() {
        // A refused push parks the cursor just inside and the very next
        // gesture is the outward push itself: that pin must not arm the
        // fresh-entry gate, or every refused push wedges the edge until
        // the user wiggles inside first ("stuck, cannot cross").
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        // Seed at the facing edge (gate on, like a (re)start there).
        router.set_local_cursor_position(1919, 540).unwrap();
        let refused = router.route(InputEvent::MouseMove { dx: 4, dy: 0 });
        assert!(matches!(refused, RoutedEvent::Local(_)));
        // The refused-push pin 8px inside: no gate from the pin itself.
        let (x, _) = router.cursor_position();
        router.place_local_cursor(x, 540).unwrap();
        // The immediate outward run crosses — no inside detour needed.
        let mut crossed = false;
        for _ in 0..40 {
            if matches!(
                router.route(InputEvent::MouseMove { dx: 30, dy: 0 }),
                RoutedEvent::Handoff { .. }
            ) {
                crossed = true;
                break;
            }
        }
        assert!(crossed);
    }

    #[test]
    fn unarmed_home_shove_returns_without_settling_first() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(1900, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: 1000, dy: 0 });
        assert!(matches!(handoff, RoutedEvent::Handoff { .. }));
        // Parked unarmed 96px inside the entry edge: shoves walk to the
        // boundary first, then the sustained escape run earns the return.
        let mut home = None;
        for _ in 0..40 {
            let result = router.route(InputEvent::MouseMove { dx: -10, dy: 0 });
            if matches!(result, RoutedEvent::ReturnHome { .. }) {
                home = Some(result);
                break;
            }
        }
        // ...a sustained home-ward shove escapes without ever settling
        // inside first — carrying the pre-restore Schmitt state (entry
        // edge known, never armed).
        let result = home.expect("sustained shove must come home eventually");
        // By the time the boundary is reached and the escape budget fills,
        // the cursor has crossed SETTLE_PX inside (96px landing → armed),
        // so the return carries armed: true. A shallow landing (32px)
        // returned armed: false; the deep landing (96px) arms before the
        // boundary is ever reached.
        assert!(matches!(
            result,
            RoutedEvent::ReturnHome {
                from: ScreenId(2),
                edge: Edge::Left,
                entry_edge: Some(Edge::Left),
                armed: true,
            }
        ));
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn unarmed_boundary_jitter_never_returns() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(1900, 540).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 1000, dy: 0 }),
            RoutedEvent::Handoff { .. }
        ));
        // Alternating jitter around the parked boundary self-cancels:
        // inside moves reset the escape run every time.
        for _ in 0..30 {
            let out = router.route(InputEvent::MouseMove { dx: -3, dy: 0 });
            assert!(!matches!(out, RoutedEvent::ReturnHome { .. }));
            let back = router.route(InputEvent::MouseMove { dx: 3, dy: 0 });
            assert!(!matches!(back, RoutedEvent::ReturnHome { .. }));
        }
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
    }

    #[test]
    fn locked_router_holds_the_cursor_locally() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_locked(true);
        assert!(router.is_locked());
        // Even a full crossing stays local while locked.
        let result = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(result, RoutedEvent::Local(_)));
        assert_eq!(router.active_remote(), None);
        router.set_locked(false);
        assert!(!router.is_locked());
        router.place_local_cursor(1900, 540).unwrap();
        let result = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(result, RoutedEvent::Handoff { .. }));
    }

    #[test]
    fn edge_crossing_needs_sustained_push() {
        // Deskflow jump-zone parity: a stray 1px overflow pins at the
        // border; only accumulated outward pressure opens the edge.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        // Walk to one px inside the right edge (cursor starts centered).
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.cursor_position(), (1919, 540));
        // A lone stray delta overflows by 1px: stays local, pinned.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 1, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1919, 540));
        // Sustained pressure accumulates across events, then crosses:
        // a firm flick opens the edge at once.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 14, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
    }

    #[test]
    fn edge_push_streak_resets_back_inside() {
        // Drift can never "save up": coming back inside restarts the run.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.active_remote(), None);
        // Back inside wipes the 2px run ...
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // ... so a fresh 10px overflow still does not cross.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 110, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.cursor_position(), (1919, 540));
        assert_eq!(router.active_remote(), None);
        // ... but uninterrupted pressure from here does.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 30, dy: 0 }),
            RoutedEvent::Handoff { .. }
        ));
    }

    #[test]
    fn edge_push_streak_resets_on_edge_change() {
        // Double mode opens both horizontal edges; a run on one edge
        // never spends toward the other.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // 2px run toward the right edge ...
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // ... then all the way to the left edge: the left run starts
        // from zero, so a 10px left overflow stays local too.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -1929, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.cursor_position(), (0, 540));
        assert_eq!(router.active_remote(), None);
        // And the earlier right-edge run is forgotten as well.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 1929, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn resync_pins_virtual_cursor_to_os_truth() {
        // The phantom-crossing root cause: integrated deltas run ahead of
        // the OS pointer that stopped at the edge. Fresh truth re-pins.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.cursor_position(), (1919, 540));
        // OS truth says the pointer is mid-screen (e.g. a warp or a
        // clamped edge stop the deltas never saw): adopt it, drop runs.
        router.resync_if_local(100, 200);
        assert_eq!(router.cursor_position(), (100, 200));
        assert_eq!(router.local_cursor_position(), (100, 200));
        // Out-of-range truth clamps instead of panicking.
        router.resync_if_local(9000, 9000);
        assert_eq!(router.cursor_position(), (1919, 1079));
        // While driving remotely the peer owns the coordinate: no-op.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff { .. }
        ));
        router.resync_if_local(5, 5);
        assert_ne!(router.cursor_position(), (5, 5));
    }

    #[test]
    fn resync_at_edge_preserves_push_run() {
        // The 0.9.5 edge regression: the per-event truth resync wiped the
        // push run even when it pinned nothing, so sustained small pushes
        // never accumulated and only giant flings crossed. Lean into the
        // edge with 1px events and identical truth: must accumulate and
        // fire like one firm push.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.cursor_position(), (1919, 540));
        let mut fired = false;
        for _ in 0..30 {
            // OS truth agrees with virtual (both clamped at the edge):
            // the pin moves nothing, the run survives.
            router.resync_if_local(1919, 540);
            if matches!(
                router.route(InputEvent::MouseMove { dx: 1, dy: 0 }),
                RoutedEvent::Handoff {
                    edge: Edge::Right,
                    ..
                }
            ) {
                fired = true;
                break;
            }
        }
        assert!(fired, "sustained 1px pushes with agreeing truth must cross");
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
    }

    #[test]
    fn post_crossing_pull_back_does_not_return_with_hold_armed() {
        // The real-world shape: cross right, keep going inside (arms the
        // entry edge), then the physical mouse comes back toward the user
        // and the REMOTE cursor slides off the entry edge. With the
        // sustained-pressure window armed that single fast pull-back must
        // clamp at the boundary, not snap control home mid-drive; a second,
        // deliberate shove (after the window) still comes home.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_return_hold(std::time::Duration::from_millis(120));
        router.set_handoff_grace(std::time::Duration::from_millis(60));
        // Cross to the peer (entry edge is our Left there).
        let mut crossed = false;
        for _ in 0..40 {
            if matches!(
                router.route(InputEvent::MouseMove { dx: 400, dy: 0 }),
                RoutedEvent::Handoff { .. }
            ) {
                crossed = true;
                break;
            }
        }
        assert!(crossed, "sustained push must cross");
        // Roam well inside so the entry edge arms.
        for _ in 0..4 {
            let out = router.route(InputEvent::MouseMove { dx: 200, dy: 0 });
            assert!(
                !matches!(out, RoutedEvent::ReturnHome { .. }),
                "roaming inside must never return"
            );
        }
        assert!(router.return_state().1, "roaming inside arms the return");
        // Reposition pull-back: past the entry edge, still inside the grace
        // window and far too short to be a sustained shove.
        for _ in 0..12 {
            let out = router.route(InputEvent::MouseMove { dx: -600, dy: 0 });
            assert!(
                !matches!(out, RoutedEvent::ReturnHome { .. }),
                "a fast pull-back must clamp, not return"
            );
        }
        // The deliberate version: press out past the edge and hold past
        // the window. The run is still the one started above, so once the
        // window and the grace have both elapsed it comes home.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let out = router.route(InputEvent::MouseMove { dx: -600, dy: 0 });
        assert!(
            matches!(out, RoutedEvent::ReturnHome { .. }),
            "a held shove after the window must still come home"
        );
    }

    #[test]
    fn default_router_keeps_the_event_only_return_rule() {
        // Zero knobs (every pure caller, including the unit tests below)
        // must behave exactly as the pre-knob releases did: no clock, no
        // grace, no delay before the armed return.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        for _ in 0..40 {
            if matches!(
                router.route(InputEvent::MouseMove { dx: 400, dy: 0 }),
                RoutedEvent::Handoff { .. }
            ) {
                break;
            }
        }
        for _ in 0..4 {
            let _ = router.route(InputEvent::MouseMove { dx: 200, dy: 0 });
        }
        let mut returned = false;
        for _ in 0..12 {
            if matches!(
                router.route(InputEvent::MouseMove { dx: -600, dy: 0 }),
                RoutedEvent::ReturnHome { .. }
            ) {
                returned = true;
                break;
            }
        }
        assert!(returned, "the default rule returns on the first brush");
    }

    #[test]
    fn resync_jump_restarts_push_run() {
        // ...but a pin that actually moves the cursor (warp, scaling
        // divergence, resolution change) still drops the stale run: the
        // old overflow was measured from a phantom position.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 959, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // Jump far away: cursor adopts truth, stale 2px run is gone.
        router.resync_if_local(100, 200);
        assert_eq!(router.cursor_position(), (100, 200));
        // Back at the edge on fresh truth: one more 2px overflow is a
        // fresh 2px run, not 4 — stays local.
        router.resync_if_local(1919, 540);
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn near_crossing_edge_flags_only_crossable_borders() {
        // Mid-screen is never near; the facing edge within margin is;
        // an unlinked edge (top) never is; lock and remote never are.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(!router.near_crossing_edge(64));
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 895, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // Cursor now at 1855: 64px from the facing right edge.
        assert!(router.near_crossing_edge(64));
        assert!(!router.near_crossing_edge(63));
        // Top edge has no neighbour in Single: never near.
        router.resync_if_local(960, 10);
        assert!(!router.near_crossing_edge(64));
        // Locked and driving states never cross.
        router.resync_if_local(1910, 540);
        router.set_locked(true);
        assert!(!router.near_crossing_edge(64));
        router.set_locked(false);
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff { .. }
        ));
        assert!(!router.near_crossing_edge(64));
    }

    #[test]
    fn edge_overflow_reports_signed_overshoot() {
        // Shared jump-zone primitive: inside is None, each edge reports
        // how far past it the step lands.
        assert_eq!(edge_overflow(1920, 1080, 100, 100, 5, 5), None);
        assert_eq!(
            edge_overflow(1920, 1080, 1919, 540, 5, 0),
            Some((Edge::Right, 5))
        );
        assert_eq!(
            edge_overflow(1920, 1080, 0, 540, -3, 0),
            Some((Edge::Left, 3))
        );
        assert_eq!(
            edge_overflow(1920, 1080, 400, 0, 0, -7),
            Some((Edge::Top, 7))
        );
        assert_eq!(
            edge_overflow(1920, 1080, 400, 1079, 0, 2),
            Some((Edge::Bottom, 2))
        );
    }

    #[test]
    fn clamp_step_pins_flings_at_the_border_and_never_wraps() {
        // A fast fling lands on the last addressable pixel, not past it
        // and never wrapped to the opposite side by a u32 cast.
        assert_eq!(clamp_step(1920, 1080, 1910, 500, 5000, 0), (1919, 500));
        assert_eq!(clamp_step(1920, 1080, 10, 500, -5000, 0), (0, 500));
        assert_eq!(clamp_step(1920, 1080, 500, 1070, 0, 5000), (500, 1079));
        assert_eq!(clamp_step(1920, 1080, 500, 10, 0, -5000), (500, 0));
        // Extreme i32 deltas stay inside on both axes.
        assert_eq!(
            clamp_step(1920, 1080, 960, 540, i32::MAX, i32::MAX),
            (1919, 1079)
        );
        assert_eq!(clamp_step(1920, 1080, 960, 540, i32::MIN, i32::MIN), (0, 0));
        // Ordinary steps are exact.
        assert_eq!(clamp_step(1920, 1080, 100, 200, 7, -9), (107, 191));
    }

    #[test]
    fn adopt_local_screen_size_clamps_and_applies() {
        // Measured geometry replaces the fallback: the virtual edge moves
        // to the visible edge and tracked cursors clamp inside.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert_eq!(router.adopt_local_screen_size(1280, 720), Some((1280, 720)));
        assert_eq!(
            router
                .layout()
                .screen(router.local_screen())
                .map(|s| (s.width, s.height)),
            Some((1280, 720))
        );
        // Cursor was centered in 1920x1080: now clamped into 1280x720.
        assert_eq!(router.cursor_position(), (960, 540));
        router.resync_if_local(5000, 5000);
        assert_eq!(router.cursor_position(), (1279, 719));
        // Zero dims or unknown screens never corrupt the layout.
        assert_eq!(router.adopt_local_screen_size(0, 720), None);
        assert_eq!(
            router
                .layout()
                .screen(router.local_screen())
                .map(|s| (s.width, s.height)),
            Some((1280, 720))
        );
    }
    #[test]
    fn adopt_peer_screen_size_applies_hello_geometry() {
        // The Hello advertisement replaces the configured fallback for
        // the peer screen only: entries map, virtual bounds, and returns
        // all work in truth instead of 1920x1080 fantasy.
        let fingerprint = "ab".repeat(32);
        let layout = Layout::pair_default("me", "peer", &fingerprint);
        let mut router = EdgeRouter::new(layout).unwrap();
        let peer = router
            .layout()
            .screens
            .iter()
            .find(|s| s.peer_fingerprint.as_deref() == Some(fingerprint.as_str()))
            .map(|s| s.id)
            .expect("paired layout carries the peer fingerprint");
        assert_eq!(
            router.adopt_peer_screen_size(&fingerprint, 1536, 864),
            Some((1536, 864))
        );
        assert_eq!(
            router.layout().screen(peer).map(|s| (s.width, s.height)),
            Some((1536, 864))
        );
        // The local screen is untouched by peer adoption.
        assert_eq!(
            router
                .layout()
                .screen(router.local_screen())
                .map(|s| (s.width, s.height)),
            Some((1920, 1080))
        );
        // Unknown fingerprints and zero dims never corrupt the layout.
        assert_eq!(router.adopt_peer_screen_size("unknown", 1536, 864), None);
        assert_eq!(router.adopt_peer_screen_size(&fingerprint, 0, 864), None);
        assert_eq!(
            router.layout().screen(peer).map(|s| (s.width, s.height)),
            Some((1536, 864))
        );
    }

    #[test]
    fn return_state_reports_the_local_idle() {
        // The accessor backs external telemetry: idle means no entry,
        // never armed.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let router = EdgeRouter::new(layout).unwrap();
        assert_eq!(router.return_state(), (None, false));
    }

    #[test]
    fn next_screen_id_never_collides() {
        let paired = Layout::pair_default("me", "peer", &"ab".repeat(32));
        assert_eq!(paired.next_screen_id(), ScreenId(3));
        assert_eq!(Layout::default().next_screen_id(), ScreenId(1));
    }

    #[test]
    fn single_peer_links_cross_only_facing_edges() {
        // Machine 1: peer on the right. The facing edge crosses; every
        // other edge — including the old "double edge" outer edge and the
        // top/bottom brushes — clamps locally and never hands off.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        assert_eq!(
            layout.edge_target(SELF_SCREEN_ID, Edge::Right),
            Some(FIRST_PEER_SCREEN_ID)
        );
        assert_eq!(layout.edge_target(SELF_SCREEN_ID, Edge::Left), None);
        assert_eq!(layout.edge_target(SELF_SCREEN_ID, Edge::Top), None);
        assert_eq!(layout.edge_target(SELF_SCREEN_ID, Edge::Bottom), None);
        let mut router = EdgeRouter::new(layout).unwrap();
        let brushed_top = router.route(InputEvent::MouseMove { dx: 0, dy: -5000 });
        assert!(matches!(brushed_top, RoutedEvent::Local(_)));
        assert_eq!(router.active_remote(), None);
        // Grids were and stay strict: the neighbour wins, nothing else.
        let mut grid = Layout::pair_default("me", "peer", &"ab".repeat(32));
        grid.screens.push(Screen {
            id: ScreenId(9),
            name: "third".into(),
            x: -1,
            y: 0,
            width: 1920,
            height: 1080,
            peer_fingerprint: Some("ff".repeat(32)),
        });
        assert_eq!(
            grid.edge_target(SELF_SCREEN_ID, Edge::Left),
            Some(ScreenId(9))
        );
        assert_eq!(grid.single_peer_screen(), None);
    }

    #[test]
    fn driving_home_returns_past_the_facing_edge() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 200, dy: 0 });
        // Exit right into the peer: entry lands 96px inside the peer's
        // left edge (never exactly on it, so resting noise cannot
        // re-fire the peer's own push budget). Pre-positioned at the
        // border: crossing runs start there (see PHANTOM_START_GUARD_PX).
        router.place_local_cursor(1900, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                target,
                target_x: 0,
                ..
            } if target == FIRST_PEER_SCREEN_ID
        ));
        // Post-entry jitter against the entry edge pins, never returns.
        let jitter = router.route(InputEvent::MouseMove { dx: -3, dy: 0 });
        assert!(matches!(jitter, RoutedEvent::Forward { .. }));
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        assert_eq!(router.cursor_position(), (93, 540));
        // Small motion while driving forwards and tracks the remote cursor.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 100, dy: 50 }),
            RoutedEvent::Forward { .. }
        ));
        assert_eq!(router.cursor_position(), (193, 590));
        // Pushing back past the facing edge returns through the MIRRORED
        // local edge (Double inverse: out the peer's left comes home
        // through the local right — Right-to-Left travel, never the
        // stale exit pixel), y mapped from the roamed remote height
        // (100,590 roamed -> same spans -> (1911,590) home) — with no
        // network round trip. The return carries the pre-restore
        // Schmitt state (settled inside, then pushed out armed).
        let back = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            back,
            RoutedEvent::ReturnHome {
                from,
                edge: Edge::Left,
                entry_edge: Some(Edge::Left),
                armed: true,
            } if from == FIRST_PEER_SCREEN_ID
        ));
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1911, 590));
    }

    #[test]
    fn single_mode_returns_through_the_facing_edge() {
        // The live single-edge desk: peer on the right. Exit local Right
        // (enter the peer's Left), settle inside, then push back out the
        // peer's Left. The return must land on the local Right edge
        // (facing the peer), never teleport to the far Left edge.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.place_local_cursor(1900, 540).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        // Settle inside so the entry edge arms.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let back = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            back,
            RoutedEvent::ReturnHome {
                edge: Edge::Left,
                ..
            }
        ));
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position().0, 1920 - 1 - RETURN_INSET_PX);
    }

    #[test]
    fn lone_peer_far_edge_clamps_without_returning() {
        // Two-machine link in Single mode, driving the peer: pushing past
        // the FAR side has nowhere arranged to go, so it pins at the
        // border and keeps driving. Only the home-facing edge ever
        // returns in Single (the old push-through rule turned every
        // far-side brush into a snap-back). Mirror Double returns
        // through either edge once settled (see
        // mirror_double_returns_through_either_edge_once_settled).
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.place_local_cursor(1900, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        // Settle first, so the clamp below proves the edge rule and not
        // the entry disarm.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let pushed = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(pushed, RoutedEvent::Forward { .. }));
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        assert_eq!(router.cursor_position(), (1919, 540));
    }

    #[test]
    fn entry_edge_jitter_never_returns_before_settling() {
        // The live desk: Mint on Windows' left; Windows exits left and
        // enters Mint 96px inside its right edge (x=1823, never exactly
        // on it, so resting noise cannot re-fire Mint's own push).
        let peer_fp = "ab".repeat(32);
        let layout = Layout {
            screens: vec![
                Screen {
                    id: ScreenId(2),
                    name: "windows".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: None,
                },
                Screen {
                    id: ScreenId(1),
                    name: "mint".into(),
                    x: -1,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: Some(peer_fp),
                },
            ],
            self_screen: Some(ScreenId(2)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(20, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                from,
                target,
                edge: Edge::Left,
                target_x: 1919,
                ..
            } if from == ScreenId(2) && target == ScreenId(1)
        ));
        // Jitter around the entry point: out, in, out — all Forward, all
        // pinned, never home. This exact sequence snapped back on 0.8.3.
        for delta in [2, -1, 1, 3, -2, 2] {
            let routed = router.route(InputEvent::MouseMove { dx: delta, dy: 0 });
            assert!(
                matches!(routed, RoutedEvent::Forward { .. }),
                "jitter dx={delta} must forward, not return"
            );
            assert_eq!(router.active_remote(), Some(ScreenId(1)));
        }
        assert_eq!(router.cursor_position(), (1828, 540));
        // Non-facing edges clamp too: the TOP and BOTTOM edges never open
        // or return (top/bottom never cross implicitly, in any mode).
        for motion in [
            InputEvent::MouseMove { dx: 0, dy: -5000 },
            InputEvent::MouseMove { dx: 0, dy: 5000 },
        ] {
            let routed = router.route(motion);
            assert!(
                matches!(routed, RoutedEvent::Forward { .. }),
                "top/bottom overflow must clamp, not return"
            );
            assert_eq!(router.active_remote(), Some(ScreenId(1)));
        }
        // The horizontal far edge also comes home in Mirror (both
        // horizontal edges face home on a lone-peer Double link): armed,
        // it is a return, not a clamp.
        let home = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(
            matches!(
                home,
                RoutedEvent::ReturnHome {
                    edge: Edge::Left,
                    ..
                }
            ),
            "mirror double returns through the other horizontal edge too, got {home:?}"
        );
        // Mirror landing (Double inverse): back through the peer's
        // LEFT edge lands 8px inside the LOCAL RIGHT edge — the cursor
        // travels Left-to-Right automatically — roamed height preserved.
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1911, 1079));
    }

    #[test]
    fn post_return_refractory_blocks_held_push_until_pullback() {
        // The ping-pong shape, mirrored: exit left, come home through
        // the far (left) peer edge, landing on the LOCAL right edge —
        // and keep holding. Without a refractory on the LANDING edge
        // the still-held shove re-opens it on the same motion and the
        // drive bounces straight back into the peer.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        // Exit the outer left edge into the peer's right edge.
        router.place_local_cursor(20, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                edge: Edge::Left,
                ..
            }
        ));
        // Settle (arms), traverse to the far edge, push out: home.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let home = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(
            matches!(
                home,
                RoutedEvent::ReturnHome {
                    edge: Edge::Left,
                    ..
                }
            ),
            "far-edge push of a settled drive must come home, got {home:?}"
        );
        assert_eq!(router.active_remote(), None);
        // Mirrored landing: out the peer's left lands 8px inside the
        // LOCAL right edge.
        assert_eq!(router.cursor_position(), (1911, 540));
        // Pushing further out the landing edge clamps, never a fresh
        // handoff — no ping-pong back into the peer.
        for _ in 0..5 {
            assert!(
                matches!(
                    router.route(InputEvent::MouseMove { dx: 500, dy: 0 }),
                    RoutedEvent::Local(_)
                ),
                "held post-return push must clamp at the landing edge"
            );
        }
        assert_eq!(router.active_remote(), None);
        // Pull back inside past the clear distance, come at the edge
        // again: a deliberate re-cross opens at once (re-approach via
        // an explicit pin, then push — the refractory is behind us).
        router.place_local_cursor(1895, 540).unwrap();
        let again = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(
                again,
                RoutedEvent::Handoff {
                    edge: Edge::Right,
                    ..
                }
            ),
            "pull-back-then-push must re-cross, got {again:?}"
        );
    }

    #[test]
    fn post_return_refractory_expires_for_a_deliberate_second_drag() {
        // The other half of the same fight: a refractory that only lifts
        // on a full 64px pull-back makes the landing edge feel dead (the
        // 0.9.83-era complaint: "much harder from the right edge"). The
        // held-shove bounce must stay blocked, but a deliberate second
        // drag — after the short duration gate — crosses immediately.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(20, 540).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Left,
                ..
            }
        ));
        // Settle, then push out the peer's far (right) edge: home.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let home = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(
            matches!(home, RoutedEvent::ReturnHome { .. }),
            "far-edge push of a settled drive must come home, got {home:?}"
        );
        assert_eq!(router.active_remote(), None);
        // The instant re-push still clamps (no same-motion bounce) ...
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        assert_eq!(router.active_remote(), None);
        // ... but once the duration gate expires, the same drag crosses.
        std::thread::sleep(std::time::Duration::from_millis(260));
        let second_drag = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(
                second_drag,
                RoutedEvent::Handoff {
                    edge: Edge::Right,
                    ..
                }
            ),
            "a deliberate second drag must cross, got {second_drag:?}"
        );
    }

    #[test]
    fn double_edge_never_dead_clamps_the_far_peer_edge() {
        // The reported hard failure: with a lone-peer Double link the
        // cursor can reach the peer's NON-entry edge while still unarmed
        // (one fling carries it across, so it is never observed 40px
        // inside to arm). That edge must still face home on a sustained
        // shove — never clamp forever. The deep budget applies while
        // unarmed, so a fling tail cannot snap control home by itself.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        // Cross into the peer through its left edge (natural adjacency).
        let crossed = router.route(InputEvent::MouseMove { dx: 959, dy: 0 });
        assert!(matches!(crossed, RoutedEvent::Local(_)));
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
        // Entry edge is the peer's left; one fling across to the peer's
        // RIGHT edge leaves the drive unarmed (never observed inside).
        // The fling itself pins (unarmed credit cap), but that edge is
        // home-facing now, so the next sustained shove comes home.
        let flung = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(flung, RoutedEvent::Forward { .. }),
            "a single unarmed fling must pin, got {flung:?}"
        );
        assert_eq!(router.active_remote(), Some(ScreenId(2)));
        let shoved = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(
                shoved,
                RoutedEvent::ReturnHome {
                    edge: Edge::Right,
                    ..
                }
            ),
            "a sustained unarmed shove must come home, not dead-clamp, got {shoved:?}"
        );
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn mid_screen_fling_pins_instead_of_crossing() {
        // Phantom-exit guard (see PHANTOM_START_GUARD_PX): a single
        // burst-folded fling from the middle of the screen must pin at
        // the border, never open a crossing — the visible cursor never
        // touched the edge. The next sustained push (now starting at
        // the border) crosses at once.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert_eq!(router.cursor_position(), (960, 540));
        let pinned = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(pinned, RoutedEvent::Local(_)),
            "mid-screen fling must pin, got {pinned:?}"
        );
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1919, 540));
        let crossed = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(
                crossed,
                RoutedEvent::Handoff {
                    edge: Edge::Right,
                    ..
                }
            ),
            "border push must cross at once, got {crossed:?}"
        );
    }

    #[test]
    fn mirror_round_trip_preserves_proportional_height() {
        // The user's exact shape (Double inverse, asymmetric heights):
        // exit local-Left at N% height enters the peer at its Right at
        // N%, and pushing out the peer's Left comes home through the
        // LOCAL Right at N% — Right-to-Left travel automatically, and
        // the way back is the same in reverse.
        let fp = "ab".repeat(32);
        let layout = Layout {
            screens: vec![
                Screen {
                    id: ScreenId(1),
                    name: "d1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: None,
                },
                Screen {
                    id: ScreenId(2),
                    name: "d2".into(),
                    x: 1,
                    y: 0,
                    width: 1536,
                    height: 864,
                    peer_fingerprint: Some(fp),
                },
            ],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        // Out local-Left at y=270 (25% of 1080): enter peer-Right at
        // 25% of 864 (216, pixel-centre fraction).
        router.place_local_cursor(20, 270).unwrap();
        let out = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(
            matches!(
                out,
                RoutedEvent::Handoff {
                    edge: Edge::Left,
                    target_x: 1535,
                    target_y: 216,
                    ..
                }
            ),
            "mirror exit must enter the peer's right edge proportionally, got {out:?}"
        );
        // Roam a little to settle (arms), then push out the peer's
        // Left edge: home through the LOCAL Right at 25% of 1080.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let home = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(
            matches!(
                home,
                RoutedEvent::ReturnHome {
                    edge: Edge::Left,
                    ..
                }
            ),
            "far-edge push must come home, got {home:?}"
        );
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1911, 270));
    }

    #[test]
    fn post_return_refractory_is_edge_specific() {
        // The refractory covers the LANDING edge only: mirrored home
        // through the peer's left edge lands on the local right, so the
        // right edge clamps while the left crosses at once.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.place_local_cursor(20, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let home = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(home, RoutedEvent::ReturnHome { .. }));
        assert_eq!(router.cursor_position(), (1911, 540));
        // Landing (right) edge: the held push clamps.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        // The other edge was never returned through: travel there and it
        // crosses at once.
        for _ in 0..4 {
            let _ = router.route(InputEvent::MouseMove { dx: -500, dy: 0 });
        }
        let out = router.route(InputEvent::MouseMove { dx: -500, dy: 0 });
        assert!(
            matches!(
                out,
                RoutedEvent::Handoff {
                    edge: Edge::Left,
                    ..
                }
            ),
            "unaffected edge must cross at once, got {out:?}"
        );
    }

    #[test]
    fn return_arms_exactly_at_the_settle_threshold() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        // Peer on the right: enter 32px inside its left edge.
        router.place_local_cursor(1900, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        // 5px more (37px inside): still disarmed — facing overflow clamps.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let clamped = router.route(InputEvent::MouseMove { dx: -100, dy: 0 });
        assert!(matches!(clamped, RoutedEvent::Forward { .. }));
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        // A few steps to 40px inside: armed — facing overflow home.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 50, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let back = router.route(InputEvent::MouseMove { dx: -100, dy: 0 });
        assert!(matches!(
            back,
            RoutedEvent::ReturnHome {
                edge: Edge::Left,
                ..
            }
        ));
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn armed_boundary_brushes_clamp_until_a_sustained_shove() {
        // Entries land 96px inside the edge; early roaming stays clear of
        // it. A small brush after settling must not end the drive (the
        // push/cross/brush/die/re-push sticky-entry cycle), while a
        // sustained shove still comes home.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        // Peer on the right: enter 96px inside its left edge.
        router.place_local_cursor(1900, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        // Settle deeper inside: armed (96 already ≥ SETTLE_PX).
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 30, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        // Walk to the boundary without accumulating a return streak:
        // every step ≤6px keeps the armed accumulator empty until the
        // cursor clamps at 0 (126 → 0 in exactly 21 steps).
        for _ in 0..21 {
            let routed = router.route(InputEvent::MouseMove { dx: -6, dy: 0 });
            assert!(matches!(routed, RoutedEvent::Forward { .. }));
        }
        assert_eq!(router.cursor_position().0, 0);
        // A small brush of the boundary with a comfortably inside reset
        // (≥3px) never ends the drive: the accumulator stays below 20.
        for _ in 0..3 {
            assert!(matches!(
                router.route(InputEvent::MouseMove { dx: -5, dy: 0 }),
                RoutedEvent::Forward { .. }
            ));
            assert!(matches!(
                router.route(InputEvent::MouseMove { dx: 5, dy: 0 }),
                RoutedEvent::Forward { .. }
            ));
        }
        // A sustained shove out of the same edge comes home.
        let _ = router.route(InputEvent::MouseMove { dx: -5, dy: 0 });
        let home = router.route(InputEvent::MouseMove { dx: -30, dy: 0 });
        assert!(
            matches!(
                home,
                RoutedEvent::ReturnHome {
                    edge: Edge::Left,
                    ..
                }
            ),
            "sustained shove must return, got {home:?}"
        );
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn return_home_maps_the_roamed_height() {
        // Exit right from local center (960, 540). Coming home keeps
        // the CURRENT remote height (see restore_local), not the exit one.
        let layout = Layout {
            screens: vec![
                Screen {
                    id: ScreenId(1),
                    name: "main".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: None,
                },
                Screen {
                    id: ScreenId(2),
                    name: "right".into(),
                    x: 1,
                    y: 0,
                    width: 1536,
                    height: 960,
                    peer_fingerprint: None,
                },
            ],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        // Exit right from near the edge (crossing runs start there).
        router.place_local_cursor(1900, 540).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2000, dy: 0 }),
            RoutedEvent::Handoff { .. }
        ));
        // Roam the remote screen down to y=801 (and settle, arming).
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 500, dy: 321 }),
            RoutedEvent::Forward { .. }
        ));
        // Sustained shove home returns at the roamed height mapped back:
        // 801/960 -> 901/1080 (pixel-centre fraction), x pins 8px inside
        // the LOCAL right edge
        // (mirrored: out the peer's left comes home through the right).
        let home = router.route(InputEvent::MouseMove { dx: -3000, dy: 0 });
        assert!(matches!(
            home,
            RoutedEvent::ReturnHome {
                edge: Edge::Left,
                ..
            }
        ));
        assert_eq!(router.active_remote(), None);
        assert_eq!(router.cursor_position(), (1911, 901));
    }

    #[test]
    fn peer_placed_drive_returns_without_settling() {
        // A peer-driven hop (chained control) has no entry edge: any
        // home-facing overflow returns immediately, anything else clamps.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(router.handoff_to(FIRST_PEER_SCREEN_ID, 0, 540).unwrap());
        let back = router.route(InputEvent::MouseMove { dx: -50, dy: 0 });
        assert!(matches!(
            back,
            RoutedEvent::ReturnHome {
                edge: Edge::Left,
                ..
            }
        ));
        assert_eq!(router.active_remote(), None);
    }

    // ---- Mode adherence contract (Double Mirror, Single) ---------------

    /// Drive one crossing into the lone peer and return the edge the
    /// drive exited through locally. The peer is always the grid-right
    /// screen with a fingerprint (lone peer).
    fn drive_into_peer(router: &mut EdgeRouter, exit_edge: Edge) -> Edge {
        match exit_edge {
            Edge::Right => router.place_local_cursor(1900, 540).unwrap(),
            Edge::Left => router.place_local_cursor(20, 540).unwrap(),
            other => panic!("test only exits horizontally, got {other:?}"),
        }
        let handoff = router.route(InputEvent::MouseMove {
            dx: match exit_edge {
                Edge::Right => 1000,
                Edge::Left => -1000,
                _ => unreachable!(),
            },
            dy: 0,
        });
        let RoutedEvent::Handoff { edge, .. } = handoff else {
            panic!("expected Handoff on {exit_edge:?}, got {handoff:?}");
        };
        edge
    }

    /// Mirror discipline: which peer edge a given local exit enters through.
    fn mirror_entry(exit_edge: Edge) -> Edge {
        exit_edge.opposite()
    }

    /// Arm the return by moving inside from the entry edge.
    fn arm_from_entry(router: &mut EdgeRouter, entry_edge: Edge) {
        match entry_edge {
            Edge::Left => {
                router.route(InputEvent::MouseMove { dx: 100, dy: 0 });
            }
            Edge::Right => {
                router.route(InputEvent::MouseMove { dx: -100, dy: 0 });
            }
            other => panic!("test only enters horizontally, got {other:?}"),
        }
    }

    fn lone_pair_layout() -> Layout {
        Layout::pair_default("me", "peer", &"ab".repeat(32))
    }

    #[test]
    fn mirror_facing_entry_returns_from_both_edges() {
        for far_push in [true, false] {
            let mut router = EdgeRouter::new(lone_pair_layout()).unwrap();
            router.set_edge_mode(EdgeMode::Double);
            router.set_double_style(DoubleEdgeStyle::Mirror);
            // Facing crossing: exit main's right edge into peer's left edge.
            let edge = drive_into_peer(&mut router, Edge::Right);
            assert_eq!(edge, Edge::Right);
            arm_from_entry(&mut router, mirror_entry(Edge::Right));
            let result = router.route(InputEvent::MouseMove {
                dx: if far_push { 4000 } else { -4000 },
                dy: 0,
            });
            assert!(
                matches!(
                    result,
                    RoutedEvent::ReturnHome {
                        from: ScreenId(2),
                        ..
                    }
                ),
                "mirror must return from both edges (far_push={far_push}), got {result:?}"
            );
        }
    }

    #[test]
    fn mirror_outer_entry_returns_from_both_edges() {
        for far_push in [true, false] {
            let mut router = EdgeRouter::new(lone_pair_layout()).unwrap();
            router.set_edge_mode(EdgeMode::Double);
            router.set_double_style(DoubleEdgeStyle::Mirror);
            // Outer crossing: exit main's LEFT edge into peer's RIGHT edge.
            let edge = drive_into_peer(&mut router, Edge::Left);
            assert_eq!(edge, Edge::Left);
            arm_from_entry(&mut router, mirror_entry(Edge::Left));
            let result = router.route(InputEvent::MouseMove {
                dx: if far_push { 4000 } else { -4000 },
                dy: 0,
            });
            assert!(
                matches!(
                    result,
                    RoutedEvent::ReturnHome {
                        from: ScreenId(2),
                        ..
                    }
                ),
                "mirror must return from both edges (far_push={far_push}), got {result:?}"
            );
        }
    }

    #[test]
    fn single_mode_only_the_facing_edge_crosses_and_returns() {
        let mut router = EdgeRouter::new(lone_pair_layout()).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        // Outer edge: no crossing at all, in either direction of push.
        router.place_local_cursor(20, 540).unwrap();
        let held = router.route(InputEvent::MouseMove { dx: -4000, dy: 0 });
        assert!(!matches!(held, RoutedEvent::Handoff { .. }));
        assert_eq!(router.active_remote(), None);
        // Facing edge: crossing opens.
        let edge = drive_into_peer(&mut router, Edge::Right);
        assert_eq!(edge, Edge::Right);
        // Returns only through the facing (left) edge: right edge clamps.
        arm_from_entry(&mut router, mirror_entry(Edge::Right));
        let held = router.route(InputEvent::MouseMove { dx: 4000, dy: 0 });
        assert!(
            !matches!(held, RoutedEvent::ReturnHome { .. }),
            "single mode must NOT return through the outer edge, got {held:?}"
        );
        let home = router.route(InputEvent::MouseMove { dx: -4000, dy: 0 });
        assert!(
            matches!(home, RoutedEvent::ReturnHome { .. }),
            "single mode must return through its facing edge, got {home:?}"
        );
    }

    #[test]
    fn opposite_edges_mirror() {
        assert_eq!(Edge::Left.opposite(), Edge::Right);
        assert_eq!(Edge::Right.opposite(), Edge::Left);
        assert_eq!(Edge::Top.opposite(), Edge::Bottom);
        assert_eq!(Edge::Bottom.opposite(), Edge::Top);
    }

    #[test]
    fn double_edge_opens_both_horizontal_edges_to_the_lone_peer() {
        // Two-machine link, peer on the right: Single crosses right only;
        // Double additionally crosses the left outer edge. Top/bottom
        // clamp in both modes.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut single = EdgeRouter::new(layout.clone()).unwrap();
        single.set_edge_mode(EdgeMode::Single);
        assert!(matches!(
            single.route(InputEvent::MouseMove { dx: -5000, dy: 0 }),
            RoutedEvent::Local(_)
        ));
        let mut double = EdgeRouter::new(layout).unwrap();
        double.set_edge_mode(EdgeMode::Double);
        double.place_local_cursor(20, 540).unwrap();
        let handoff = double.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                target,
                edge: Edge::Left,
                target_x: 1919,
                ..
            } if target == FIRST_PEER_SCREEN_ID
        ));
        // The stateless receiver hop agrees, per mode.
        let layout2 = Layout::pair_default("me", "peer", &"ab".repeat(32));
        assert!(layout2
            .handoff_for_motion(
                SELF_SCREEN_ID,
                0,
                540,
                -50,
                0,
                EdgeMode::Single,
                DoubleEdgeStyle::Mirror
            )
            .is_none());
        let hop = layout2
            .handoff_for_motion(
                SELF_SCREEN_ID,
                0,
                540,
                -50,
                0,
                EdgeMode::Double,
                DoubleEdgeStyle::Mirror,
            )
            .expect("double mode must hand off the outer edge");
        assert_eq!(hop.target, FIRST_PEER_SCREEN_ID);
        assert_eq!(hop.target_x, 1823);
        // Proportional height across asymmetric dims: exit right at
        // y=540 of 1080 lands at 432 of 864 (pixel-centre fraction, not
        // clamped, not stretched); the way back maps 432 -> 540 exactly
        // (pixel-centre fractions round-trip).
        let mut tall = Layout::pair_default("me", "peer", &"ab".repeat(32));
        for screen in &mut tall.screens {
            if screen.id == FIRST_PEER_SCREEN_ID {
                screen.width = 1536;
                screen.height = 864;
            }
        }
        let hop = tall
            .handoff_for_motion(
                SELF_SCREEN_ID,
                1919,
                540,
                50,
                0,
                EdgeMode::Double,
                DoubleEdgeStyle::Mirror,
            )
            .expect("right edge must hand off");
        assert_eq!(
            (hop.target, hop.target_x, hop.target_y),
            (FIRST_PEER_SCREEN_ID, 96, 432)
        );
        assert_eq!(map_coordinate(432, 864, 1080), 540);
        // Top and bottom never cross implicitly, even doubled.
        assert!(layout2
            .handoff_for_motion(
                SELF_SCREEN_ID,
                960,
                0,
                0,
                -50,
                EdgeMode::Double,
                DoubleEdgeStyle::Mirror
            )
            .is_none());
        // Grids stay facing-only in Double mode: the third screen owns
        // the left edge, so no fallback fires there.
        let mut grid = Layout::pair_default("me", "peer", &"ab".repeat(32));
        grid.screens.push(Screen {
            id: ScreenId(9),
            name: "third".into(),
            x: -1,
            y: 0,
            width: 1920,
            height: 1080,
            peer_fingerprint: Some("ff".repeat(32)),
        });
        let mut grid_router = EdgeRouter::new(grid).unwrap();
        grid_router.set_edge_mode(EdgeMode::Double);
        grid_router.place_local_cursor(20, 540).unwrap();
        let routed = grid_router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            routed,
            RoutedEvent::Handoff { target, .. } if target == ScreenId(9)
        ));
    }

    #[test]
    fn double_edge_style_maps_entry_for_exit() {
        assert_eq!(
            DoubleEdgeStyle::Mirror.entry_for_exit(Edge::Left),
            Edge::Right
        );
        assert_eq!(
            DoubleEdgeStyle::Mirror.entry_for_exit(Edge::Right),
            Edge::Left
        );
    }

    #[test]
    fn legacy_fixed_styles_deserialize_as_mirror() {
        // Configs written by older releases carried "FixedLeft" and
        // "FixedRight"; both must load as Mirror (the only surviving
        // Double-edge discipline) instead of failing daemon startup.
        let left: DoubleEdgeStyle = serde_json::from_str(r#""FixedLeft""#).unwrap();
        let right: DoubleEdgeStyle = serde_json::from_str(r#""FixedRight""#).unwrap();
        assert_eq!(left, DoubleEdgeStyle::Mirror);
        assert_eq!(right, DoubleEdgeStyle::Mirror);
    }

    #[test]
    fn live_layout_change_moves_crossings_without_relink() {
        let peer = "ab".repeat(32);
        let mut left_layout = Layout::pair_default("me", "peer", &peer);
        left_layout.place_peer(&peer, Edge::Left).unwrap();
        // Default (peer on the right): the right edge is the Single edge.
        let mut router = EdgeRouter::new(Layout::pair_default("me", "peer", &peer)).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.adopt_local_screen_size(1600, 900);
        router.place_local_cursor(1580, 450).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        // Placement cannot move the ground under an active drive.
        assert!(router.set_layout(left_layout.clone()).is_err());
        // A settled router applies the edit live, keeps measured dims,
        // and crosses through the newly facing edge only.
        let mut router = EdgeRouter::new(Layout::pair_default("me", "peer", &peer)).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.adopt_local_screen_size(1600, 900);
        router.set_layout(left_layout).unwrap();
        assert_eq!(
            router.layout().self_screen().map(|s| (s.width, s.height)),
            Some((1600, 900)),
            "placement edits must never overwrite measured geometry"
        );
        router.place_local_cursor(20, 450).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Left,
                ..
            }
        ));
        let peer = "ab".repeat(32);
        let mut left_layout = Layout::pair_default("me", "peer", &peer);
        left_layout.place_peer(&peer, Edge::Left).unwrap();
        let mut router = EdgeRouter::new(left_layout).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.place_local_cursor(1580, 540).unwrap();
        assert!(
            !matches!(
                router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
                RoutedEvent::Handoff { .. }
            ),
            "the old exit edge must no longer cross in Single mode"
        );
    }

    #[test]
    fn peer_report_return_mirrors_and_refracts_both_edges() {
        // Regression for the "exit the peer's far edge, bounce straight back
        // inside the peer's entry edge" class: the peer-initiated return
        // (this router path) must land on the same mirrored edge a
        // controller-side ReturnHome lands on, and must arm the post-return
        // refractory so the outward shove cannot re-open the crossing.
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        // Exit LOCAL RIGHT into the peer's LEFT edge; the peer reports a
        // push out ITS right edge (positive remainder).
        let mut router = EdgeRouter::new(layout.clone()).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(1910, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                edge: Edge::Right,
                target_x: 0,
                ..
            }
        ));
        let remote = router.active_remote().expect("drive must be active");
        // Roam deep enough to arm the armed flag and prove the return does
        // not care about the armed bit for landing.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 500, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let landed = router.return_from_peer_report(remote, (6, 0)).unwrap();
        assert_eq!(landed, (RETURN_INSET_PX, 540));
        assert_eq!(router.active_remote(), None);
        // Refractory: a held leftward shove at the LEFT landing clamps and
        // never re-opens a crossing or comes home again.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -5000, dy: 0 }),
            RoutedEvent::Local(..)
        ));
        assert_eq!(router.active_remote(), None);

        // Exit LOCAL LEFT (peer enters MIRRORED at its RIGHT edge); the peer
        // reports a push out ITS left edge (negative remainder).
        let mut router = EdgeRouter::new(layout.clone()).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(10, 300).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                edge: Edge::Left,
                target_x: 1919,
                ..
            }
        ));
        let remote = router.active_remote().expect("drive must be active");
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -200, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let landed = router.return_from_peer_report(remote, (-5, 0)).unwrap();
        assert_eq!(landed.0, 1920 - 1 - RETURN_INSET_PX);
        assert_eq!(landed.1, 300);
        assert_eq!(router.post_return_edge, Some(Edge::Right));

        // Single mode lands on the FACING local edge: exiting local
        // Right entered the peer's Left, so a return out of the peer's
        // Left must land on the local Right edge (not the far Left).
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Single);
        router.place_local_cursor(1910, 540).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        let remote = router.active_remote().expect("drive must be active");
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 500, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let landed = router.return_from_peer_report(remote, (-9, 0)).unwrap();
        assert_eq!(landed.0, 1920 - 1 - RETURN_INSET_PX);
        assert_eq!(router.post_return_edge, Some(Edge::Right));
        // The held rightward shove cannot bounce back into the peer.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 5000, dy: 0 }),
            RoutedEvent::Local(..)
        ));
    }

    #[test]
    fn peer_report_sign_maps_vertical_edges_too() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        // Vertical round trip: enter from the RIGHT edge, roam inside, and
        // have the peer report a push out ITS top edge (negative vertical
        // remainder). Mirror does not invert Top/Bottom, so we land on Top.
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(1910, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        let remote = router.active_remote().expect("drive must be active");
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 300, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let landed = router.return_from_peer_report(remote, (0, -7)).unwrap();
        assert_eq!(landed.1, RETURN_INSET_PX);
        assert_eq!(router.post_return_edge, Some(Edge::Top));
    }

    #[test]
    fn peer_report_vertical_and_fallback_round_trip() {
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(1910, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        let remote = router.active_remote().expect("drive must be active");
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 300, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let saved = router.local_cursor_position();
        let landed = router.return_from_peer_report(remote, (0, 0)).unwrap();
        assert_eq!(landed, saved);
        // The pre-exit pixel sits on the right boundary, so the refractory
        // must be armed there.
        assert_eq!(router.post_return_edge, Some(Edge::Right));
        assert!(router.active_remote().is_none());

        // A peer id that is not the active remote is refused outright.
        let mut router =
            EdgeRouter::new(Layout::pair_default("me", "peer", &"ab".repeat(32))).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        assert!(router
            .return_from_peer_report(ScreenId(77), (1, 0))
            .is_err());
    }

    #[test]
    fn mirror_double_returns_through_either_edge_once_settled() {
        // Peer on the right, Double Mirror: exit LEFT (the outer edge)
        // enters the peer at its RIGHT edge (inverse).
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_edge_mode(EdgeMode::Double);
        router.set_double_style(DoubleEdgeStyle::Mirror);
        router.place_local_cursor(20, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: -5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                edge: Edge::Left,
                target_x: 1919,
                ..
            }
        ));
        // Settle inside (arms the drive), then push back out the ENTRY
        // edge: inverse return, no need to cross the whole peer screen.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -100, dy: 0 }),
            RoutedEvent::Forward { .. }
        ));
        let home = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(
            matches!(
                home,
                RoutedEvent::ReturnHome {
                    edge: Edge::Right,
                    ..
                }
            ),
            "settled drive must return through the entry edge, got {home:?}"
        );
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn grid_far_edge_clamps_without_returning() {
        // Three in a row: driving the middle screen, its far edge stops
        // at the border and keeps driving (no automatic third hop).
        let mut layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        layout.screens.push(Screen {
            id: ScreenId(9),
            name: "third".into(),
            x: 2,
            y: 0,
            width: 1920,
            height: 1080,
            peer_fingerprint: Some("ff".repeat(32)),
        });
        let mut router = EdgeRouter::new(layout).unwrap();
        router.place_local_cursor(1900, 540).unwrap();
        let _ = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        let pushed = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(pushed, RoutedEvent::Forward { .. }));
        assert_eq!(router.active_remote(), Some(FIRST_PEER_SCREEN_ID));
        assert_eq!(router.cursor_position(), (1919, 540));
    }

    #[test]
    fn restores_saved_local_position_when_remote_handoff_fails() {
        let layout = Layout {
            screens: vec![screen(1, "main", 0, 0), screen(2, "right", 1, 0)],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 200, dy: 0 }),
            RoutedEvent::Local(InputEvent::MouseMove { .. })
        ));
        // Walk to the border first (crossing runs start there), then the
        // saved home is the border position the handoff leaves from.
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 759, dy: 0 }),
            RoutedEvent::Local(InputEvent::MouseMove { .. })
        ));
        let saved = router.cursor_position();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: 2000, dy: 0 }),
            RoutedEvent::Handoff {
                target: ScreenId(2),
                ..
            }
        ));
        assert_eq!(router.local_cursor_position(), saved);
        assert_eq!(router.restore_local(ScreenId(2)).unwrap(), saved);
        assert_eq!(router.cursor_position(), saved);
        assert_eq!(router.active_remote(), None);
    }

    #[test]
    fn pair_default_puts_machine1_left_with_one_exit_edge() {
        let layout = Layout::pair_default("laptop", "mint", &"ab".repeat(32));
        assert_eq!(layout.validate(), Ok(()));
        assert_eq!(layout.self_screen, Some(SELF_SCREEN_ID));
        assert_eq!(layout.peer_exit_edge(), Some(Edge::Right));
        // Facing edges agree across the pair: A pushes right into B.
        let handoff = layout
            .handoff_for_motion(
                SELF_SCREEN_ID,
                1919,
                540,
                50,
                0,
                EdgeMode::Single,
                DoubleEdgeStyle::Mirror,
            )
            .expect("right edge must hand off");
        assert_eq!(handoff.target, FIRST_PEER_SCREEN_ID);
        assert_eq!(handoff.target_x, 96);
        // No grid neighbour on the outer edge — and a single-peer link no
        // longer crosses there either (strict facing edges only).
        assert_eq!(layout.neighbor_for_edge(SELF_SCREEN_ID, Edge::Left), None);
        assert_eq!(layout.edge_target(SELF_SCREEN_ID, Edge::Left), None);
    }

    #[test]
    fn both_sides_number_themselves_one_and_route_by_name() {
        // The deterministic convention: both machines are self=1, peer=2.
        // Handoffs name the device, so the numbering never has to agree —
        // this is what the old mirror heuristic (self=2 on one side, dealt
        // by a peer-book race) broke in both directions at once.
        let laptop = Layout::pair_default("laptop", "mint", &"cd".repeat(32));
        let mint = Layout::pair_default("mint", "laptop", &"ef".repeat(32));
        assert_eq!(laptop.self_screen, Some(SELF_SCREEN_ID));
        assert_eq!(mint.self_screen, Some(SELF_SCREEN_ID));
        assert_eq!(
            laptop.screen_by_name("mint").map(|s| s.id),
            Some(FIRST_PEER_SCREEN_ID)
        );
        assert_eq!(
            mint.screen_by_name("laptop").map(|s| s.id),
            Some(FIRST_PEER_SCREEN_ID)
        );
        // Fresh defaults face right on both sides (the dialer keeps this;
        // the station mirrors to the left on first inbound).
        assert_eq!(laptop.peer_exit_edge(), Some(Edge::Right));
        assert_eq!(mint.peer_exit_edge(), Some(Edge::Right));
    }

    #[test]
    fn screens_resolve_by_device_name_for_handoff_routing() {
        let fp = "ee".repeat(32);
        let layout = Layout::pair_default("me", "peer", &fp);
        assert_eq!(
            layout.screen_by_name("me").map(|s| s.id),
            Some(SELF_SCREEN_ID)
        );
        assert_eq!(
            layout
                .screen_by_name("peer")
                .and_then(|s| s.peer_fingerprint.clone()),
            Some(fp)
        );
        assert!(layout.screen_by_name("stranger").is_none());
    }

    #[test]
    fn place_peer_moves_exit_edge_and_refuses_collisions() {
        let fp = &"cd".repeat(32);
        let mut layout = Layout::pair_default("a", "b", fp);
        layout.place_peer(fp, Edge::Top).expect("top must be free");
        assert_eq!(layout.validate(), Ok(()));
        assert_eq!(layout.peer_exit_edge(), Some(Edge::Top));
        layout
            .place_peer(fp, Edge::Right)
            .expect("right must be free");
        assert_eq!(layout.peer_exit_edge(), Some(Edge::Right));

        // A third screen on the left blocks moving the peer there.
        layout.screens.push(Screen {
            id: ScreenId(9),
            name: "third".into(),
            x: -1,
            y: 0,
            width: 1920,
            height: 1080,
            peer_fingerprint: None,
        });
        assert!(layout.place_peer(fp, Edge::Left).is_err());
        // An unknown fingerprint cannot be placed.
        assert!(layout.place_peer(&"ff".repeat(32), Edge::Left).is_err());
        // And a layout without a peer screen cannot place one.
        layout
            .screens
            .retain(|screen| screen.peer_fingerprint.is_none());
        assert!(layout.place_peer(fp, Edge::Left).is_err());
    }

    #[test]
    fn adopt_linked_peer_replaces_a_stale_pair_slot_and_refreshes_names() {
        let old_fp = "aa".repeat(32);
        let live_fp = "bb".repeat(32);
        let mut layout = Layout::pair_default("hs01", "OLD-LAPTOP", &old_fp);
        layout.screens[1].width = 1536;
        layout.screens[1].height = 864;
        let stale_id = layout.screens[1].id;
        // A two-machine pair with no matching fingerprint reuses the one
        // stale peer slot in place (same id/cell/geometry), refreshing both
        // name and fingerprint.
        assert_eq!(
            layout.adopt_linked_peer("ys01", &live_fp, Edge::Right),
            Ok(true)
        );
        assert_eq!(layout.screens.len(), 2);
        assert_eq!(layout.screens[1].id, stale_id);
        assert_eq!(layout.screens[1].x, 1);
        assert_eq!(layout.screens[1].y, 0);
        assert_eq!(layout.screens[1].width, 1536);
        assert_eq!(layout.screens[1].height, 864);
        assert_eq!(layout.screens[1].name, "ys01");
        assert_eq!(
            layout.screens[1].peer_fingerprint.as_deref(),
            Some(live_fp.as_str())
        );
        assert_eq!(layout.validate(), Ok(()));
        // Idempotent afterwards: uppercase stored fingerprint still matches.
        assert_eq!(
            layout.adopt_linked_peer("ys01", &live_fp.to_uppercase(), Edge::Right),
            Ok(false)
        );
        // Existing matching screen keeps its position while healing a name.
        assert_eq!(
            layout.adopt_linked_peer("ys01-renamed", &live_fp, Edge::Right),
            Ok(true)
        );
        assert_eq!(layout.screens[1].name, "ys01-renamed");
        assert_eq!(layout.screens[1].x, 1);
    }

    #[test]
    fn adopt_linked_peer_appends_to_meshes_without_moving_existing_screens() {
        let stale_fp = "aa".repeat(32);
        let live_fp = "bb".repeat(32);
        let mut layout = Layout {
            screens: vec![
                screen(1, "self", 0, 0),
                screen(2, "left-peer", -1, 0),
                Screen {
                    id: ScreenId(3),
                    name: "top-peer".into(),
                    x: 0,
                    y: -1,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: Some("cc".repeat(32)),
                },
            ],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        layout.screens[1].peer_fingerprint = Some(stale_fp);
        let snapshot: Vec<_> = layout.screens[..2].to_vec();
        // Preferred side Right is free -> appended at (1,0) with next id,
        // leaving every existing mesh screen untouched.
        assert_eq!(
            layout.adopt_linked_peer("live", &live_fp, Edge::Right),
            Ok(true)
        );
        assert_eq!(layout.screens.len(), 4);
        assert_eq!(layout.screens[..2], snapshot);
        let added = layout.screens.last().unwrap();
        assert_eq!(added.id, ScreenId(4));
        assert_eq!(added.name, "live");
        assert_eq!((added.x, added.y), (1, 0));
        assert_eq!(added.peer_fingerprint.as_deref(), Some(live_fp.as_str()));
        assert_eq!(layout.validate(), Ok(()));

        // Adding another peer on an occupied side scans to the nearest
        // free cell instead of colliding or replacing an existing screen.
        let other_fp = "dd".repeat(32);
        assert_eq!(
            layout.adopt_linked_peer("other", &other_fp, Edge::Right),
            Ok(true)
        );
        let added = layout.screens.last().unwrap();
        assert_eq!(added.id, ScreenId(5));
        assert_eq!((added.x, added.y), (2, 0));
        assert_eq!(layout.validate(), Ok(()));

        // No usable self screen is an error, never a destructive guess.
        let mut orphan = Layout::default();
        assert!(orphan
            .adopt_linked_peer("live", &live_fp, Edge::Right)
            .is_err());
    }

    #[test]
    fn reciprocal_peer_sides_are_opposite_and_case_insensitive() {
        assert_eq!(reciprocal_peer_side("0c07", "fb58"), Edge::Right);
        assert_eq!(reciprocal_peer_side("fb58", "0c07"), Edge::Left);
        assert_eq!(reciprocal_peer_side("0C07", "fb58"), Edge::Right);
    }

    #[test]
    fn wrap_never_targets_the_screen_itself_in_diagonal_layouts() {
        // Three diagonal screens: every row and column holds exactly one
        // screen, so outer-edge wrap must clamp (None), never return the
        // screen itself as its own neighbour.
        let layout = Layout {
            screens: vec![
                screen(1, "a", 0, 0),
                screen(2, "b", 1, 1),
                screen(3, "c", 2, 2),
            ],
            self_screen: Some(ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        for id in [ScreenId(1), ScreenId(2), ScreenId(3)] {
            for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                assert_ne!(
                    layout.neighbor_for_edge(id, edge),
                    Some(id),
                    "wrap must never self-target ({id:?} {edge:?})"
                );
            }
        }
        // Diagonal neighbours are not row/column neighbours either.
        assert_eq!(layout.neighbor_for_edge(ScreenId(1), Edge::Right), None);
        assert_eq!(layout.neighbor_for_edge(ScreenId(1), Edge::Bottom), None);
        assert_eq!(layout.neighbor_for_edge(ScreenId(3), Edge::Left), None);
    }

    #[test]
    fn double_mode_lone_pair_respects_the_horizontal_axis_toggle() {
        // With horizontal edges off, the Double-mode lone-peer fallback
        // must not cross at either horizontal outer edge.
        let mut layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        layout.horizontal_edges = false;
        // Facing edge (right): neighbour lookup is axis-gated already.
        assert_eq!(layout.neighbor_for_edge(SELF_SCREEN_ID, Edge::Right), None);
        // Back edge (left): the Double fallback would have returned the
        // peer; the toggle must clamp it instead, at both the stateless
        // handoff and the edge-target resolution.
        assert_eq!(layout.edge_target(SELF_SCREEN_ID, Edge::Left), None);
        assert!(layout
            .handoff_for_motion(
                SELF_SCREEN_ID,
                0,
                540,
                -50,
                0,
                EdgeMode::Double,
                DoubleEdgeStyle::Mirror,
            )
            .is_none());
        // Sanity: with the axis back on, the same motion crosses (Double
        // return path still works).
        let mut layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        layout.horizontal_edges = true;
        assert!(layout
            .handoff_for_motion(
                SELF_SCREEN_ID,
                0,
                540,
                -50,
                0,
                EdgeMode::Double,
                DoubleEdgeStyle::Mirror,
            )
            .is_some());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Double-edge entry discipline for a lone-peer link: which peer edge a
/// crossing enters through. Mirror (default) keeps the inverse mapping —
/// exiting Left enters the peer at its Right edge and vice versa — so
/// each side's exit edge faces the other side's entry edge — the classic
/// double-edge feel. Legacy `FixedLeft` / `FixedRight` values in old
/// configs deserialize as Mirror (see the aliases below).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
/// Retained as a single-variant enum for configuration compatibility:
/// legacy configs written by older releases carried "FixedLeft" /
/// "FixedRight"; the serde aliases accept them and map them onto Mirror
/// (the only remaining double-edge discipline). Never construct anything
/// else.
pub enum DoubleEdgeStyle {
    /// Inverse entry (the classic double-edge feel).
    #[default]
    #[serde(alias = "FixedLeft", alias = "FixedRight")]
    Mirror,
}

impl DoubleEdgeStyle {
    /// The peer edge a crossing enters through. Mirror inverts the exit
    /// edge; legacy "Fixed" values deserialize as Mirror. Pure for tests.
    pub fn entry_for_exit(self, exit: Edge) -> Edge {
        match self {
            DoubleEdgeStyle::Mirror => exit.opposite(),
        }
    }
}

impl Edge {
    /// The edge facing the opposite direction: exiting locally through
    /// Left enters the peer through its Right edge, and vice versa.
    pub fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }
}
