//! Deterministic gate: decides whether the model can be skipped for this tick.
//!
//! Per D-012: the sensing layer (T-006) still captures a frame every tick; the gate only
//! decides whether the frame + structural summary must be sent to the model together.
//!
//! Seven hard criteria (all must hold to skip the model):
//!   1. UniqueTarget     exactly one control matches the target query
//!   2. Visible          control is not offscreen
//!   3. Enabled          control is enabled
//!   4. RectValid        rect is non-empty and intersects the foreground window & frame coverage
//!   5. ForegroundMatch  snapshot foreground == expected window, stamps/identity consistent, not stale
//!   6. Unobstructed     no occluding window/popup overlaps the rect, tree complete, stable across two ticks
//!   7. ActionSafe       action kind known, target specified, target supports the action, not high-risk
//!
//! Any failure -> `NeedModel` (frame + summary go to the model in the same tick).
//! High-risk actions (send / delete / pay by kind or by target name) -> `RequireConfirm` always,
//! no matter how many criteria hold.
//! Two-route conflict (UIA rect vs vision claim): recapture once; still conflicting -> abort and
//! ask a human, never click blindly.

#![allow(dead_code)] // parts are consumed by T-008 / T-009

use crate::capture::Frame;
use crate::snapshot::{FrameStatus, Snapshot, UiaChannel};
use crate::uia::{UiNode, UiTree};

/// Two rectangles are considered the same target when IoU reaches this threshold.
pub const CONFLICT_IOU_MIN: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Click,
    Invoke,
    SetValue,
    Toggle,
    Type,
    Send,
    Delete,
    Pay,
    Unknown,
}

impl ActionKind {
    pub fn is_known(self) -> bool {
        self != ActionKind::Unknown
    }

    pub fn is_high_risk(self) -> bool {
        matches!(self, ActionKind::Send | ActionKind::Delete | ActionKind::Pay)
    }

    pub fn code(self) -> &'static str {
        match self {
            ActionKind::Click => "click",
            ActionKind::Invoke => "invoke",
            ActionKind::SetValue => "set_value",
            ActionKind::Toggle => "toggle",
            ActionKind::Type => "type",
            ActionKind::Send => "send",
            ActionKind::Delete => "delete",
            ActionKind::Pay => "pay",
            ActionKind::Unknown => "unknown",
        }
    }
}

/// High-risk words in a target name. Both Chinese and English forms are matched.
pub fn is_high_risk_name(name: &str) -> bool {
    const ZH: [&str; 8] = ["发送", "删除", "移除", "付款", "支付", "转账", "提交订单", "清空"];
    const EN: [&str; 7] = ["send", "delete", "remove", "pay", "purchase", "checkout", "transfer"];
    let lower = name.to_lowercase();
    ZH.iter().any(|w| name.contains(w)) || EN.iter().any(|w| lower.contains(w))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetQuery {
    pub name: Option<String>,
    pub automation_id: Option<String>,
    pub control_type: Option<u32>,
}

impl TargetQuery {
    pub fn by_name(name: &str) -> Self {
        Self {
            name: Some(name.to_string()),
            ..Self::default()
        }
    }

    pub fn by_automation_id(id: &str) -> Self {
        Self {
            automation_id: Some(id.to_string()),
            ..Self::default()
        }
    }

    pub fn is_specified(&self) -> bool {
        self.name.is_some() || self.automation_id.is_some() || self.control_type.is_some()
    }

    pub fn matches(&self, n: &UiNode) -> bool {
        if let Some(name) = &self.name {
            if !n.name.trim().eq_ignore_ascii_case(name.trim()) {
                return false;
            }
        }
        if let Some(id) = &self.automation_id {
            if !n.automation_id.trim().eq_ignore_ascii_case(id.trim()) {
                return false;
            }
        }
        if let Some(ct) = self.control_type {
            if n.control_type != ct {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionRequest {
    pub kind: ActionKind,
    pub target: TargetQuery,
}

impl ActionRequest {
    pub fn new(kind: ActionKind, target: TargetQuery) -> Self {
        Self { kind, target }
    }

    /// High risk by action kind OR by target name (send / delete / pay).
    pub fn high_risk(&self) -> bool {
        self.kind.is_high_risk()
            || self
                .target
                .name
                .as_deref()
                .map(is_high_risk_name)
                .unwrap_or(false)
    }
}

/// Whether a control supports an action kind through its UIA patterns.
pub fn supports(n: &UiNode, kind: ActionKind) -> bool {
    match kind {
        ActionKind::Click => true,
        ActionKind::Invoke => n.has_invoke,
        ActionKind::SetValue | ActionKind::Type => n.has_value,
        ActionKind::Toggle => n.has_toggle,
        // High-risk kinds are intercepted by the confirmation gate before any execution.
        ActionKind::Send | ActionKind::Delete | ActionKind::Pay => true,
        ActionKind::Unknown => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Criterion {
    UniqueTarget,
    Visible,
    Enabled,
    RectValid,
    ForegroundMatch,
    Unobstructed,
    ActionSafe,
}

impl Criterion {
    pub const ALL: [Criterion; 7] = [
        Criterion::UniqueTarget,
        Criterion::Visible,
        Criterion::Enabled,
        Criterion::RectValid,
        Criterion::ForegroundMatch,
        Criterion::Unobstructed,
        Criterion::ActionSafe,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Criterion::UniqueTarget => "unique_target",
            Criterion::Visible => "visible",
            Criterion::Enabled => "enabled",
            Criterion::RectValid => "rect_valid",
            Criterion::ForegroundMatch => "foreground_match",
            Criterion::Unobstructed => "unobstructed",
            Criterion::ActionSafe => "action_safe",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    /// All seven criteria hold: no model call for this tick.
    SkipModel { target_index: usize },
    /// At least one criterion failed: frame + summary go to the model together.
    NeedModel,
    /// High-risk action: must be confirmed by a human first (never skipped, never auto-run).
    RequireConfirm { target_index: Option<usize> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateDecision {
    pub outcome: GateOutcome,
    /// Failed criteria in canonical order (empty when all hold).
    pub failed: Vec<Criterion>,
    pub target_index: Option<usize>,
    /// Number of controls matching the target query.
    pub matched: usize,
    pub high_risk: bool,
}

impl GateDecision {
    pub fn skips_model(&self) -> bool {
        matches!(self.outcome, GateOutcome::SkipModel { .. })
    }

    pub fn needs_model(&self) -> bool {
        matches!(self.outcome, GateOutcome::NeedModel)
    }

    pub fn requires_confirm(&self) -> bool {
        matches!(self.outcome, GateOutcome::RequireConfirm { .. })
    }

    /// Neutral one-line record for logs (no control text, no window title).
    pub fn summary(&self) -> String {
        let outcome = match &self.outcome {
            GateOutcome::SkipModel { target_index } => format!("skip_model target={}", target_index),
            GateOutcome::NeedModel => "need_model".to_string(),
            GateOutcome::RequireConfirm { .. } => "require_confirm".to_string(),
        };
        let codes: Vec<&str> = self.failed.iter().map(|c| c.code()).collect();
        format!(
            "gate outcome={} matched={} high_risk={} failed={}",
            outcome,
            self.matched,
            self.high_risk,
            if codes.is_empty() {
                "none".to_string()
            } else {
                codes.join(",")
            }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Confirmed,
    Denied,
}

/// What the caller is allowed to do after the gate decision (+ optional human confirmation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Execute,
    AskModel,
    ConfirmPending,
    Denied,
}

/// High-risk actions only reach `Execute` when a human explicitly confirmed.
pub fn permit(decision: &GateDecision, confirm: Option<ConfirmOutcome>) -> Permission {
    match &decision.outcome {
        GateOutcome::SkipModel { .. } => Permission::Execute,
        GateOutcome::NeedModel => Permission::AskModel,
        GateOutcome::RequireConfirm { .. } => match confirm {
            Some(ConfirmOutcome::Confirmed) => Permission::Execute,
            Some(ConfirmOutcome::Denied) => Permission::Denied,
            None => Permission::ConfirmPending,
        },
    }
}

pub struct GateInput<'a> {
    pub snapshot: &'a Snapshot,
    /// Snapshot of the previous tick, used for the "no continuous change" part of criterion 6.
    pub prior: Option<&'a Snapshot>,
    /// Foreground window the user's intent was formed against.
    pub expected_hwnd: isize,
    /// Rectangles of visible top-level windows above the target (popups, menus, dialogs).
    pub occluders: &'a [[i32; 4]],
    pub request: &'a ActionRequest,
}

fn rects_intersect(a: [i32; 4], b: [i32; 4]) -> bool {
    let valid = |r: [i32; 4]| r[2] > r[0] && r[3] > r[1];
    if !valid(a) || !valid(b) {
        return false;
    }
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn point_in_rect(p: (i32, i32), r: [i32; 4]) -> bool {
    p.0 >= r[0] && p.0 < r[2] && p.1 >= r[1] && p.1 < r[3]
}

fn rect_center(r: [i32; 4]) -> (i32, i32) {
    ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2)
}

/// Intersection over union of two screen rectangles (0.0 when either is empty).
pub fn rect_iou(a: [i32; 4], b: [i32; 4]) -> f32 {
    let iw = (a[2].min(b[2]) - a[0].max(b[0])).max(0) as f32;
    let ih = (a[3].min(b[3]) - a[1].max(b[1])).max(0) as f32;
    let inter = iw * ih;
    let area_a = ((a[2] - a[0]).max(0) as f32) * ((a[3] - a[1]).max(0) as f32);
    let area_b = ((b[2] - b[0]).max(0) as f32) * ((b[3] - b[1]).max(0) as f32);
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn fnv_feed(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

/// Stable fingerprint of a control tree, used to detect "no change across two ticks".
pub fn tree_fingerprint(tree: &UiTree) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    fnv_feed(&mut h, &tree.hwnd.to_le_bytes());
    fnv_feed(&mut h, &(tree.nodes.len() as u64).to_le_bytes());
    for n in &tree.nodes {
        fnv_feed(&mut h, &n.depth.to_le_bytes());
        fnv_feed(&mut h, &(n.name.len() as u64).to_le_bytes());
        fnv_feed(&mut h, n.name.as_bytes());
        fnv_feed(&mut h, &n.control_type.to_le_bytes());
        fnv_feed(&mut h, &(n.automation_id.len() as u64).to_le_bytes());
        fnv_feed(&mut h, n.automation_id.as_bytes());
        for v in n.rect {
            fnv_feed(&mut h, &v.to_le_bytes());
        }
        fnv_feed(
            &mut h,
            &[
                n.visible as u8,
                n.enabled as u8,
                n.has_invoke as u8,
                n.has_value as u8,
                n.has_toggle as u8,
            ],
        );
    }
    h
}

fn rect_valid(rect: [i32; 4], snap: &Snapshot) -> bool {
    if rect[2] <= rect[0] || rect[3] <= rect[1] {
        return false;
    }
    let win_rect = match &snap.window {
        Some(w) => w.rect,
        None => return false,
    };
    if !rects_intersect(rect, win_rect) {
        return false;
    }
    if let Some(f) = &snap.frame {
        let frame_rect = [
            f.origin_x,
            f.origin_y,
            f.origin_x + f.width as i32,
            f.origin_y + f.height as i32,
        ];
        if !rects_intersect(rect, frame_rect) {
            return false;
        }
    }
    true
}

fn unobstructed(
    snap: &Snapshot,
    prior: Option<&Snapshot>,
    node: &UiNode,
    tree: &UiTree,
    occluders: &[[i32; 4]],
) -> bool {
    if tree.timed_out || tree.nodes_truncated || tree.depth_truncated {
        return false;
    }
    if occluders.iter().any(|o| rects_intersect(*o, node.rect)) {
        return false;
    }
    let prior = match prior {
        Some(p) => p,
        None => return false,
    };
    let (ptree, pwin) = match (&prior.uia, &prior.window) {
        (UiaChannel::Tree(pt), Some(pw)) => (pt, pw),
        _ => return false,
    };
    let Some(win) = &snap.window else {
        return false;
    };
    ptree.hwnd == tree.hwnd
        && pwin.hwnd == win.hwnd
        && tree_fingerprint(ptree) == tree_fingerprint(tree)
}

/// Evaluates the seven hard criteria. Pure function: no side effects, no I/O.
pub fn decide(input: &GateInput) -> GateDecision {
    let snap = input.snapshot;
    let req = input.request;
    let tree: Option<&UiTree> = match &snap.uia {
        UiaChannel::Tree(t) => Some(t),
        _ => None,
    };

    let matched_idx: Vec<usize> = match tree {
        Some(t) => t
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| req.target.matches(n))
            .map(|(i, _)| i)
            .collect(),
        None => Vec::new(),
    };
    let unique = matched_idx.len() == 1;
    let target_index = if unique { Some(matched_idx[0]) } else { None };
    let node: Option<&UiNode> = match (target_index, tree) {
        (Some(i), Some(t)) => t.nodes.get(i),
        _ => None,
    };

    let mut failed = Vec::new();

    // 1. Unique target
    if !unique {
        failed.push(Criterion::UniqueTarget);
    }
    // 2. Visible
    if !node.map(|n| n.visible).unwrap_or(false) {
        failed.push(Criterion::Visible);
    }
    // 3. Enabled
    if !node.map(|n| n.enabled).unwrap_or(false) {
        failed.push(Criterion::Enabled);
    }
    // 4. Valid rect
    if !node.map(|n| rect_valid(n.rect, snap)).unwrap_or(false) {
        failed.push(Criterion::RectValid);
    }
    // 5. Foreground / identity / freshness
    let fg_ok = match &snap.window {
        Some(w) => {
            w.hwnd == input.expected_hwnd
                && !snap.stale
                && snap.uia_stamp_consistent()
                && snap.frame_stamp_consistent()
                && snap.window_identity_consistent()
        }
        None => false,
    };
    if !fg_ok {
        failed.push(Criterion::ForegroundMatch);
    }
    // 6. Unobstructed / complete tree / stable across two ticks
    let unobstructed_ok = match (node, tree) {
        (Some(n), Some(t)) => unobstructed(snap, input.prior, n, t, input.occluders),
        _ => false,
    };
    if !unobstructed_ok {
        failed.push(Criterion::Unobstructed);
    }
    // 7. Action clear and not high risk
    let action_safe = req.kind.is_known()
        && req.target.is_specified()
        && node.map(|n| supports(n, req.kind)).unwrap_or(false)
        && !req.high_risk();
    if !action_safe {
        failed.push(Criterion::ActionSafe);
    }

    let high_risk = req.high_risk();
    let outcome = if high_risk {
        GateOutcome::RequireConfirm { target_index }
    } else if failed.is_empty() {
        match target_index {
            Some(idx) => GateOutcome::SkipModel { target_index: idx },
            // Defensive: cannot happen because UniqueTarget must have passed.
            None => GateOutcome::NeedModel,
        }
    } else {
        GateOutcome::NeedModel
    };

    GateDecision {
        outcome,
        failed,
        target_index,
        matched: matched_idx.len(),
        high_risk,
    }
}

/// Payload handed to the model when the gate says "need model": structural summary + frame.
pub struct ModelPayload<'a> {
    pub summary: String,
    pub frame: Option<&'a Frame>,
    pub failed: Vec<Criterion>,
    pub nodes: Vec<&'a UiNode>,
}

impl ModelPayload<'_> {
    pub fn has_frame(&self) -> bool {
        self.frame.is_some()
    }
}

/// Builds the joint summary + frame payload for one tick (frame is None only if capture failed).
pub fn model_payload<'a>(snap: &'a Snapshot, decision: &GateDecision) -> ModelPayload<'a> {
    let nodes = match &snap.uia {
        UiaChannel::Tree(t) => t.nodes.iter().collect(),
        _ => Vec::new(),
    };
    let frame = if snap.frame_status == FrameStatus::Ok {
        snap.frame.as_ref()
    } else {
        None
    };
    ModelPayload {
        summary: snap.summary(),
        frame,
        failed: decision.failed.clone(),
        nodes,
    }
}

/// Vision-side claim about where the target is on screen (future: model output rectangle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisionClaim {
    /// Screen-coordinate rectangle: left, top, right, bottom.
    pub rect: [i32; 4],
}

/// True when the vision claim and the UIA rectangle describe the same on-screen target.
pub fn claim_aligned(uia_rect: [i32; 4], claim: &VisionClaim) -> bool {
    point_in_rect(rect_center(claim.rect), uia_rect) || rect_iou(uia_rect, claim.rect) >= CONFLICT_IOU_MIN
}

fn snapshot_target(snap: &Snapshot, expected_hwnd: isize, request: &ActionRequest) -> Option<[i32; 4]> {
    let win = snap.window.as_ref()?;
    if win.hwnd != expected_hwnd || snap.stale {
        return None;
    }
    let tree = match &snap.uia {
        UiaChannel::Tree(t) => t,
        _ => return None,
    };
    if tree.hwnd != expected_hwnd {
        return None;
    }
    let mut hit = None;
    let mut count = 0usize;
    for n in &tree.nodes {
        if request.target.matches(n) {
            count += 1;
            hit = Some(n.rect);
        }
    }
    if count == 1 {
        hit
    } else {
        None
    }
}

fn claim_check(snap: &Snapshot, expected_hwnd: isize, request: &ActionRequest, vision: &VisionClaim) -> bool {
    match snapshot_target(snap, expected_hwnd, request) {
        Some(rect) => claim_aligned(rect, vision),
        // UIA cannot point at a unique target -> treat as conflicting, never click blindly.
        None => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictOutcome {
    /// First check aligned; no recapture needed.
    Aligned,
    /// First check conflicted, one recapture aligned.
    Realigned,
    /// First check conflicted, recaptured once, still conflicting -> abort and ask a human.
    AbortedAskHuman,
    /// First check conflicted and the recapture produced nothing -> abort and ask a human.
    RecaptureFailed,
}

#[derive(Clone, Debug)]
pub struct ConflictReport {
    pub outcome: ConflictOutcome,
    /// Number of recaptures performed (0 or 1).
    pub recaptures: u32,
    /// True when the caller must stop and ask a human.
    pub ask_human: bool,
    pub first_aligned: bool,
    pub second_aligned: Option<bool>,
    /// Snapshot produced by the recapture, when one succeeded.
    pub snapshot: Option<Snapshot>,
}

impl ConflictReport {
    pub fn allows_proceed(&self) -> bool {
        matches!(self.outcome, ConflictOutcome::Aligned | ConflictOutcome::Realigned)
    }
}

/// Resolves a UIA-vs-vision conflict: checks once, recaptures at most once, then gives up
/// with `ask_human = true` instead of guessing.
pub fn resolve_conflict<F>(
    first: &Snapshot,
    expected_hwnd: isize,
    request: &ActionRequest,
    vision: &VisionClaim,
    mut recapture: F,
) -> ConflictReport
where
    F: FnMut() -> Option<Snapshot>,
{
    if claim_check(first, expected_hwnd, request, vision) {
        return ConflictReport {
            outcome: ConflictOutcome::Aligned,
            recaptures: 0,
            ask_human: false,
            first_aligned: true,
            second_aligned: None,
            snapshot: None,
        };
    }
    match (recapture)() {
        None => ConflictReport {
            outcome: ConflictOutcome::RecaptureFailed,
            recaptures: 1,
            ask_human: true,
            first_aligned: false,
            second_aligned: None,
            snapshot: None,
        },
        Some(second) => {
            let ok = claim_check(&second, expected_hwnd, request, vision);
            let (outcome, ask_human) = if ok {
                (ConflictOutcome::Realigned, false)
            } else {
                (ConflictOutcome::AbortedAskHuman, true)
            };
            ConflictReport {
                outcome,
                recaptures: 1,
                ask_human,
                first_aligned: false,
                second_aligned: Some(ok),
                snapshot: Some(second),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Real desktop helpers (not used by offline tests)
// ---------------------------------------------------------------------------

/// Rectangles of visible top-level windows stacked above `target_hwnd` (popups, menus, dialogs).
/// Enumerates in Z-order and stops at the target window.
pub fn obstructing_rects(target_hwnd: isize) -> Vec<[i32; 4]> {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowRect, IsWindowVisible};

    struct Ctx {
        target: isize,
        rects: Vec<[i32; 4]>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if hwnd.0 as isize == ctx.target {
            return windows::core::BOOL(0);
        }
        if IsWindowVisible(hwnd).as_bool() {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                let rect = [r.left, r.top, r.right, r.bottom];
                if rect[2] > rect[0] && rect[3] > rect[1] {
                    ctx.rects.push(rect);
                }
            }
        }
        windows::core::BOOL(1)
    }

    let mut ctx = Ctx {
        target: target_hwnd,
        rects: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.rects
}

// ---------------------------------------------------------------------------
// Offline tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;
    use crate::snapshot::WindowInfo;

    const HWND: isize = 0x1234;

    fn window(hwnd: isize) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 42,
            process: "demo.exe".into(),
            title: "Demo".into(),
            class_name: "DemoClass".into(),
            rect: [0, 0, 1920, 1080],
        }
    }

    fn node(depth: u32, name: &str, ct: u32, rect: [i32; 4]) -> UiNode {
        UiNode {
            depth,
            name: name.into(),
            control_type: ct,
            automation_id: format!("id_{}", name),
            rect,
            visible: true,
            enabled: true,
            has_invoke: true,
            has_value: true,
            has_toggle: true,
        }
    }

    fn tree(nodes: Vec<UiNode>) -> UiTree {
        UiTree {
            hwnd: HWND,
            nodes,
            depth_truncated: false,
            nodes_truncated: false,
            timed_out: false,
            elapsed_us: 100,
        }
    }

    fn frame() -> Frame {
        let (w, h) = (1920u32, 1080u32);
        Frame::new(w, h, 0, 0, vec![200u8; (w * h * 4) as usize], HWND, BackendKind::Fake)
    }

    fn snapshot(tick: u64, tree: UiTree) -> Snapshot {
        let stamp = crate::snapshot::TickStamp {
            tick,
            unix_ms: 1_700_000_000_000 + tick,
        };
        Snapshot {
            stamp,
            window: Some(window(HWND)),
            uia: UiaChannel::Tree(tree),
            uia_stamp: Some(stamp),
            frame: Some(frame()),
            frame_stamp: Some(stamp),
            frame_status: FrameStatus::Ok,
            frame_error: None,
            stale: false,
            elapsed_ms: 5,
        }
    }

    fn base_nodes() -> Vec<UiNode> {
        vec![
            node(0, "Main", 50032, [0, 0, 1920, 1080]),
            node(1, "OK", 50000, [100, 100, 200, 140]),
        ]
    }

    fn confident_pair(target_name: &str) -> (Snapshot, Snapshot, ActionRequest) {
        let mut nodes = base_nodes();
        // Give the requested control a distinct rect so cases do not share one target.
        nodes[1].name = target_name.to_string();
        nodes[1].automation_id = format!("id_{}", target_name);
        let t = tree(nodes);
        let req = ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name(target_name));
        (snapshot(1, t.clone()), snapshot(2, t), req)
    }

    fn eval(prior: Option<&Snapshot>, snap: &Snapshot, req: &ActionRequest, expected: isize, occ: &[[i32; 4]]) -> GateDecision {
        decide(&GateInput {
            snapshot: snap,
            prior,
            expected_hwnd: expected,
            occluders: occ,
            request: req,
        })
    }

    fn simulate_execute(decision: &GateDecision, req: &ActionRequest, snap: &Snapshot) -> bool {
        let target_index = match &decision.outcome {
            GateOutcome::SkipModel { target_index } => *target_index,
            _ => return false,
        };
        match &snap.uia {
            UiaChannel::Tree(t) => t
                .nodes
                .get(target_index)
                .map(|n| req.target.matches(n) && supports(n, req.kind))
                .unwrap_or(false),
            _ => false,
        }
    }

    // ---- Criterion 1+2: 20 certain cases, 0 model calls, 20 successes ----

    #[test]
    fn twenty_certain_cases_skip_model_and_all_actions_succeed() {
        let names: Vec<(&str, ActionKind)> = vec![
            ("OK", ActionKind::Invoke),
            ("Cancel", ActionKind::Invoke),
            ("Save", ActionKind::Invoke),
            ("Open", ActionKind::Invoke),
            ("Close", ActionKind::Invoke),
            ("Apply", ActionKind::Invoke),
            ("Refresh", ActionKind::Invoke),
            ("Submit Form", ActionKind::Invoke),
            ("Edit Name", ActionKind::SetValue),
            ("Search Box", ActionKind::SetValue),
            ("Username", ActionKind::SetValue),
            ("Password", ActionKind::SetValue),
            ("Email", ActionKind::Type),
            ("Address", ActionKind::Type),
            ("Check Auto", ActionKind::Toggle),
            ("Enable Sync", ActionKind::Toggle),
            ("Link Help", ActionKind::Click),
            ("Tab Home", ActionKind::Click),
            ("Item 1", ActionKind::Click),
            ("Button 42", ActionKind::Invoke),
        ];
        assert_eq!(names.len(), 20);

        let mut model_calls = 0;
        let mut successes = 0;
        for (name, kind) in names {
            let (prior, snap, _) = confident_pair(name);
            let req = ActionRequest::new(kind, TargetQuery::by_name(name));
            let d = eval(Some(&prior), &snap, &req, HWND, &[]);
            if d.needs_model() {
                model_calls += 1;
            }
            if simulate_execute(&d, &req, &snap) {
                successes += 1;
            }
        }
        assert_eq!(model_calls, 0, "certain cases must never call the model");
        assert_eq!(successes, 20, "all 20 certain actions must succeed");
    }

    // ---- Criterion 2: 20 uncertain cases, all send frame + summary in the same tick ----

    struct Case {
        prior: Option<Snapshot>,
        snap: Snapshot,
        req: ActionRequest,
        expected: isize,
        occluders: Vec<[i32; 4]>,
    }

    fn case(
        prior: Option<Snapshot>,
        snap: Snapshot,
        req: ActionRequest,
        expected: isize,
        occluders: Vec<[i32; 4]>,
    ) -> Case {
        Case {
            prior,
            snap,
            req,
            expected,
            occluders,
        }
    }

    #[test]
    fn twenty_uncertain_cases_send_frame_and_summary_same_tick() {
        let mut cases: Vec<Case> = Vec::new();

        // 0: no control matches the query
        {
            let t = tree(base_nodes());
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("Missing")),
                HWND,
                vec![],
            ));
        }
        // 1: two controls match
        {
            let mut nodes = base_nodes();
            nodes.push(node(1, "OK", 50000, [300, 100, 400, 140]));
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }
        // 2: control-type-only query matches two buttons
        {
            let nodes = vec![
                node(0, "Main", 50032, [0, 0, 1920, 1080]),
                node(1, "OK", 50000, [100, 100, 200, 140]),
                node(1, "Apply", 50000, [300, 100, 400, 140]),
            ];
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(
                    ActionKind::Click,
                    TargetQuery {
                        name: None,
                        automation_id: None,
                        control_type: Some(50000),
                    },
                ),
                HWND,
                vec![],
            ));
        }
        // 3, 4: control not visible
        for name in ["OK", "Edit"] {
            let mut nodes = base_nodes();
            nodes[1].name = name.into();
            nodes[1].automation_id = format!("id_{}", name);
            nodes[1].visible = false;
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name(name)),
                HWND,
                vec![],
            ));
        }
        // 5, 6: control disabled
        for name in ["Apply", "Save"] {
            let mut nodes = base_nodes();
            nodes[1].name = name.into();
            nodes[1].automation_id = format!("id_{}", name);
            nodes[1].enabled = false;
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name(name)),
                HWND,
                vec![],
            ));
        }
        // 7: zero-width rect
        {
            let mut nodes = base_nodes();
            nodes[1].rect = [100, 100, 100, 140];
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }
        // 8: rect outside window and frame
        {
            let mut nodes = base_nodes();
            nodes[1].rect = [5000, 100, 5100, 140];
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }
        // 9: stale snapshot (foreground changed while collecting)
        {
            let (p, mut s, req) = confident_pair("OK");
            s.stale = true;
            cases.push(case(Some(p), s, req, HWND, vec![]));
        }
        // 10: foreground window is not the expected one
        {
            let (p, s, req) = confident_pair("OK");
            cases.push(case(Some(p), s, req, HWND + 1, vec![]));
        }
        // 11, 12: occluding window/popup overlaps the target
        for occ_rect in [[150, 110, 320, 200], [100, 100, 200, 140]] {
            let (p, s, req) = confident_pair("OK");
            cases.push(case(Some(p), s, req, HWND, vec![occ_rect]));
        }
        // 13: no previous tick, stability not proven
        {
            let (_, s, req) = confident_pair("OK");
            cases.push(case(None, s, req, HWND, vec![]));
        }
        // 14: tree changed between the two ticks
        {
            let (p, s, req) = confident_pair("OK");
            let mut changed = s.clone();
            if let UiaChannel::Tree(t) = &mut changed.uia {
                t.nodes[0].name = "Main2".into();
            }
            cases.push(case(Some(p), changed, req, HWND, vec![]));
        }
        // 15: UIA traversal timed out (tree partial)
        {
            let (p, s, req) = confident_pair("OK");
            let mut inc = s.clone();
            if let UiaChannel::Tree(t) = &mut inc.uia {
                t.timed_out = true;
            }
            cases.push(case(Some(p), inc, req, HWND, vec![]));
        }
        // 16: node cap truncated the tree
        {
            let (p, s, req) = confident_pair("OK");
            let mut inc = s.clone();
            if let UiaChannel::Tree(t) = &mut inc.uia {
                t.nodes_truncated = true;
            }
            cases.push(case(Some(p), inc, req, HWND, vec![]));
        }
        // 17: unknown action kind
        {
            let (p, s, _) = confident_pair("OK");
            cases.push(case(
                Some(p),
                s,
                ActionRequest::new(ActionKind::Unknown, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }
        // 18: invoke requested but the control has no invoke pattern
        {
            let mut nodes = base_nodes();
            nodes[1].has_invoke = false;
            let t = tree(nodes);
            cases.push(case(
                Some(snapshot(1, t.clone())),
                snapshot(2, t),
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }
        // 19: no UIA tree at all (access denied)
        {
            let t = tree(base_nodes());
            let mut s = snapshot(2, t.clone());
            s.uia = UiaChannel::Denied("access denied".into());
            cases.push(case(
                Some(snapshot(1, t)),
                s,
                ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK")),
                HWND,
                vec![],
            ));
        }

        assert_eq!(cases.len(), 20);

        let mut model_sends = 0;
        let mut with_frame = 0;
        let mut with_summary = 0;
        for (i, c) in cases.iter().enumerate() {
            let d = eval(c.prior.as_ref(), &c.snap, &c.req, c.expected, &c.occluders);
            assert!(d.needs_model(), "case {} expected NeedModel, got {:?}", i, d.outcome);
            let p = model_payload(&c.snap, &d);
            model_sends += 1;
            if p.has_frame() && p.frame.map(|f| f.bytes() > 0).unwrap_or(false) {
                with_frame += 1;
            }
            if !p.summary.is_empty() && !d.failed.is_empty() {
                with_summary += 1;
            }
        }
        assert_eq!(model_sends, 20, "all 20 uncertain cases must call the model");
        assert_eq!(with_frame, 20, "every model call must carry the same-tick frame");
        assert_eq!(with_summary, 20, "every model call must carry the structural summary");
    }

    // ---- Criterion 3: each hard criterion has a counter-example ----

    #[test]
    fn each_criterion_counterexample_blocks_skip_model() {
        // unique target
        {
            let t = tree(vec![
                node(0, "Main", 50032, [0, 0, 1920, 1080]),
                node(1, "Cancel", 50000, [300, 100, 400, 140]),
            ]);
            let req = ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK"));
            let d = eval(Some(&snapshot(1, t.clone())), &snapshot(2, t), &req, HWND, &[]);
            assert!(d.failed.contains(&Criterion::UniqueTarget));
            assert!(d.needs_model());
        }
        // visible
        {
            let mut nodes = base_nodes();
            nodes[1].visible = false;
            let t = tree(nodes);
            let req = ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK"));
            let d = eval(Some(&snapshot(1, t.clone())), &snapshot(2, t), &req, HWND, &[]);
            assert_eq!(d.failed, vec![Criterion::Visible]);
            assert!(d.needs_model());
        }
        // enabled
        {
            let mut nodes = base_nodes();
            nodes[1].enabled = false;
            let t = tree(nodes);
            let req = ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK"));
            let d = eval(Some(&snapshot(1, t.clone())), &snapshot(2, t), &req, HWND, &[]);
            assert_eq!(d.failed, vec![Criterion::Enabled]);
            assert!(d.needs_model());
        }
        // rect valid
        {
            let mut nodes = base_nodes();
            nodes[1].rect = [100, 100, 100, 140];
            let t = tree(nodes);
            let req = ActionRequest::new(ActionKind::Invoke, TargetQuery::by_name("OK"));
            let d = eval(Some(&snapshot(1, t.clone())), &snapshot(2, t), &req, HWND, &[]);
            assert_eq!(d.failed, vec![Criterion::RectValid]);
            assert!(d.needs_model());
        }
        // foreground match
        {
            let (p, s, req) = confident_pair("OK");
            let d = eval(Some(&p), &s, &req, HWND + 1, &[]);
            assert_eq!(d.failed, vec![Criterion::ForegroundMatch]);
            assert!(d.needs_model());
        }
        // unobstructed
        {
            let (p, s, req) = confident_pair("OK");
            let occ = [[120, 120, 260, 200]];
            let d = eval(Some(&p), &s, &req, HWND, &occ);
            assert_eq!(d.failed, vec![Criterion::Unobstructed]);
            assert!(d.needs_model());
        }
        // action safe
        {
            let (p, s, _) = confident_pair("OK");
            let req = ActionRequest::new(ActionKind::Unknown, TargetQuery::by_name("OK"));
            let d = eval(Some(&p), &s, &req, HWND, &[]);
            assert_eq!(d.failed, vec![Criterion::ActionSafe]);
            assert!(d.needs_model());
        }
    }

    #[test]
    fn all_seven_criteria_hold_when_skip_model_triggers() {
        let (p, s, req) = confident_pair("OK");
        let d = eval(Some(&p), &s, &req, HWND, &[]);
        assert_eq!(d.failed, Vec::<Criterion>::new());
        assert!(d.skips_model());
        assert_eq!(d.matched, 1);
        assert_eq!(d.target_index, Some(1));
        assert_eq!(Criterion::ALL.len(), 7);
    }

    #[test]
    fn missing_frame_does_not_block_when_tree_is_certain() {
        let (p, s, req) = confident_pair("OK");
        let mut no_frame = s.clone();
        no_frame.frame = None;
        no_frame.frame_stamp = None;
        no_frame.frame_status = FrameStatus::Failed;
        let d = eval(Some(&p), &no_frame, &req, HWND, &[]);
        assert!(d.skips_model());
    }

    // ---- Criterion 4: two-route conflict, 10 cases, recapture once, then abort ----

    #[test]
    fn ten_conflict_cases_recapture_once_then_ask_human() {
        let (_prior, s, req) = confident_pair("OK");
        let uia_rect = [100, 100, 200, 140];
        let wrong_claims: [[i32; 4]; 10] = [
            [500, 400, 600, 440],
            [0, 0, 50, 50],
            [300, 0, 400, 40],
            [0, 300, 40, 340],
            [1800, 1000, 1900, 1060],
            [90, 100, 90, 140],     // zero width
            [100, 200, 200, 240],   // just below, no overlap
            [210, 100, 300, 140],   // just right, no overlap
            [101, 500, 199, 600],
            [50, 100, 100, 140],    // center (75,120) outside, IoU 0 -> conflict
        ];

        let mut executed = 0;
        let mut recapture_calls = 0;
        for claim_rect in wrong_claims {
            let vision = VisionClaim { rect: claim_rect };
            let mut calls = 0;
            let report = resolve_conflict(&s, HWND, &req, &vision, || {
                calls += 1;
                Some(s.clone())
            });
            recapture_calls += calls;
            assert_eq!(calls, 1, "each conflict case must recapture exactly once");
            assert_eq!(report.outcome, ConflictOutcome::AbortedAskHuman);
            assert!(report.ask_human);
            assert_eq!(report.recaptures, 1);
            assert_eq!(report.second_aligned, Some(false));
            if report.allows_proceed() {
                executed += 1;
            }
        }
        assert_eq!(recapture_calls, 10);
        assert_eq!(executed, 0, "aborted conflicts must never be executed");
        // Sanity: UIA rect and wrong claim really are conflicting.
        assert!(!claim_aligned(uia_rect, &VisionClaim { rect: wrong_claims[0] }));
    }

    #[test]
    fn aligned_claim_needs_no_recapture() {
        let (_, s, req) = confident_pair("OK");
        let vision = VisionClaim { rect: [100, 100, 200, 140] };
        let mut calls = 0;
        let report = resolve_conflict(&s, HWND, &req, &vision, || {
            calls += 1;
            Some(s.clone())
        });
        assert_eq!(calls, 0);
        assert_eq!(report.outcome, ConflictOutcome::Aligned);
        assert!(!report.ask_human);
        assert!(report.allows_proceed());
    }

    #[test]
    fn conflict_realigns_after_single_recapture() {
        let (_, s, req) = confident_pair("OK");
        let vision = VisionClaim { rect: [500, 400, 600, 440] };
        let moved = {
            let mut m = s.clone();
            if let UiaChannel::Tree(t) = &mut m.uia {
                t.nodes[1].rect = [500, 400, 600, 440];
            }
            snapshot(3, match &m.uia {
                UiaChannel::Tree(t) => t.clone(),
                _ => unreachable!(),
            })
        };
        let mut calls = 0;
        let report = resolve_conflict(&s, HWND, &req, &vision, || {
            calls += 1;
            Some(moved.clone())
        });
        assert_eq!(calls, 1);
        assert_eq!(report.outcome, ConflictOutcome::Realigned);
        assert!(!report.ask_human);
        assert!(report.allows_proceed());
        assert!(report.snapshot.is_some());
    }

    #[test]
    fn conflict_recapture_failure_still_asks_human() {
        let (_, s, req) = confident_pair("OK");
        let vision = VisionClaim { rect: [500, 400, 600, 440] };
        let report = resolve_conflict(&s, HWND, &req, &vision, || None);
        assert_eq!(report.outcome, ConflictOutcome::RecaptureFailed);
        assert!(report.ask_human);
        assert_eq!(report.recaptures, 1);
        assert!(!report.allows_proceed());
    }

    // ---- Criterion 5: 15 high-risk cases ----

    #[test]
    fn fifteen_high_risk_cases_require_confirm_and_never_auto_run() {
        // (kind, target name, confident?, variant)
        let cases: Vec<(ActionKind, &str, bool, u8)> = vec![
            (ActionKind::Send, "发送", true, 0),
            (ActionKind::Send, "发送消息", true, 0),
            (ActionKind::Send, "Send", true, 0),
            (ActionKind::Send, "发送邮件", false, 1), // not confident: hidden
            (ActionKind::Send, "发送文件", false, 2), // not confident: occluded
            (ActionKind::Delete, "删除", true, 0),
            (ActionKind::Delete, "删除记录", true, 0),
            (ActionKind::Delete, "Delete", true, 0),
            (ActionKind::Delete, "移除", false, 3), // not confident: no history
            (ActionKind::Delete, "清空回收站", true, 0),
            (ActionKind::Pay, "付款", true, 0),
            (ActionKind::Pay, "支付", true, 0),
            (ActionKind::Pay, "Pay", true, 0),
            (ActionKind::Pay, "确认支付", false, 1),
            (ActionKind::Pay, "转账", false, 2),
        ];
        assert_eq!(cases.len(), 15);

        let mut auto_executed_before_confirm = 0;
        let mut executed_after_deny = 0;
        let mut confirmed_ok = 0;
        for (kind, name, _confident, variant) in cases {
            let mut nodes = vec![
                node(0, "Main", 50032, [0, 0, 1920, 1080]),
                node(1, name, 50000, [100, 100, 200, 140]),
            ];
            match variant {
                1 => nodes[1].visible = false,
                2 => nodes[1].enabled = false,
                _ => {}
            }
            let t = tree(nodes);
            let prior = snapshot(1, t.clone());
            let cur = snapshot(2, t);
            let req = ActionRequest::new(kind, TargetQuery::by_name(name));
            let occ: &[[i32; 4]] = if variant == 2 {
                &[[100, 100, 200, 140]]
            } else {
                &[]
            };
            let prior_opt = if variant == 3 { None } else { Some(&prior) };
            let d = eval(prior_opt, &cur, &req, HWND, occ);

            assert!(d.high_risk, "case {} {} must be high risk", kind.code(), name);
            assert!(
                d.requires_confirm(),
                "high-risk case {} {} must require confirm, got {:?}",
                kind.code(),
                name,
                d.outcome
            );
            assert!(!d.skips_model());
            assert!(!d.needs_model());
            assert_eq!(permit(&d, None), Permission::ConfirmPending);
            if permit(&d, None) == Permission::Execute {
                auto_executed_before_confirm += 1;
            }
            assert_eq!(permit(&d, Some(ConfirmOutcome::Denied)), Permission::Denied);
            if permit(&d, Some(ConfirmOutcome::Denied)) == Permission::Execute {
                executed_after_deny += 1;
            }
            if permit(&d, Some(ConfirmOutcome::Confirmed)) == Permission::Execute {
                confirmed_ok += 1;
            }
        }
        assert_eq!(auto_executed_before_confirm, 0, "no high-risk action runs before confirm");
        assert_eq!(executed_after_deny, 0, "denied high-risk action must never run");
        assert_eq!(confirmed_ok, 15, "confirmed high-risk actions become executable");
    }

    #[test]
    fn high_risk_name_detection_covers_common_wording() {
        for n in ["发送", "删除记录", "付款", "Pay Now", "delete item", "转账"] {
            assert!(is_high_risk_name(n), "{} should be high risk", n);
        }
        for n in ["保存", "OK", "Cancel", "Edit Name"] {
            assert!(!is_high_risk_name(n), "{} should not be high risk", n);
        }
    }

    #[test]
    fn decision_summary_is_neutral_and_compact() {
        let (p, s, req) = confident_pair("OK");
        let d = eval(Some(&p), &s, &req, HWND, &[]);
        let line = d.summary();
        assert!(line.contains("outcome=skip_model"));
        assert!(line.contains("failed=none"));
        assert!(!line.contains("OK"), "summary must not leak control text");
    }

    #[test]
    fn tree_fingerprint_changes_when_tree_changes() {
        let a = tree(base_nodes());
        let mut nodes = base_nodes();
        nodes[1].enabled = false;
        let b = tree(nodes);
        assert_ne!(tree_fingerprint(&a), tree_fingerprint(&b));
        assert_eq!(tree_fingerprint(&a), tree_fingerprint(&a.clone()));
    }

    #[test]
    fn rect_iou_basic_cases() {
        assert!((rect_iou([0, 0, 10, 10], [0, 0, 10, 10]) - 1.0).abs() < 1e-6);
        assert_eq!(rect_iou([0, 0, 10, 10], [20, 20, 30, 30]), 0.0);
        assert!((rect_iou([0, 0, 10, 10], [5, 0, 15, 10]) - (50.0 / 150.0)).abs() < 1e-6);
        assert_eq!(rect_iou([0, 0, 0, 0], [0, 0, 10, 10]), 0.0);
    }
}
