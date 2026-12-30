//! UIA channel: reads the foreground window's control tree only.
//! Traversal is bounded by configurable depth / node limits and a time budget, and runs on
//! short-lived worker threads so a hung target can never block the caller.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationInvokePattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_NamePropertyId, UIA_TogglePatternId, UIA_ValuePatternId,
};

pub const DEFAULT_MAX_DEPTH: u32 = 6;
pub const DEFAULT_MAX_NODES: usize = 200;
pub const DEFAULT_TIMEOUT_MS: u64 = 100;

/// Configurable limits. Defaults: depth 6, nodes 200, timeout 100ms.
/// Overridable via env HANDEYE_UIA_MAX_DEPTH / HANDEYE_UIA_MAX_NODES / HANDEYE_UIA_TIMEOUT_MS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiaLimits {
    pub max_depth: u32,
    pub max_nodes: usize,
    pub timeout_ms: u64,
}

impl Default for UiaLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

impl UiaLimits {
    pub fn sanitized(mut self) -> Self {
        self.max_depth = self.max_depth.min(64);
        self.max_nodes = self.max_nodes.clamp(1, 10_000);
        self.timeout_ms = self.timeout_ms.clamp(1, 5_000);
        self
    }

    pub fn from_env() -> Self {
        let mut l = Self::default();
        if let Ok(v) = std::env::var("HANDEYE_UIA_MAX_DEPTH") {
            if let Ok(n) = v.trim().parse::<u32>() {
                l.max_depth = n;
            }
        }
        if let Ok(v) = std::env::var("HANDEYE_UIA_MAX_NODES") {
            if let Ok(n) = v.trim().parse::<usize>() {
                l.max_nodes = n;
            }
        }
        if let Ok(v) = std::env::var("HANDEYE_UIA_TIMEOUT_MS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                l.timeout_ms = n;
            }
        }
        l.sanitized()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiNode {
    pub depth: u32,
    pub name: String,
    pub control_type: u32,
    pub automation_id: String,
    /// Screen coordinates: left, top, right, bottom.
    pub rect: [i32; 4],
    /// true when not offscreen.
    pub visible: bool,
    pub enabled: bool,
    pub has_invoke: bool,
    pub has_value: bool,
    pub has_toggle: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiTree {
    pub hwnd: isize,
    pub nodes: Vec<UiNode>,
    pub depth_truncated: bool,
    pub nodes_truncated: bool,
    pub timed_out: bool,
    pub elapsed_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiaResult {
    Tree(UiTree),
    /// No UIA tree available for this window.
    Empty,
    /// Access denied (e.g. elevated window / protected surface).
    Denied(String),
    /// Too many UIA calls already stuck in flight.
    Busy,
    Failed(String),
}

pub trait UiaSource: Send + Sync + 'static {
    fn capture(&self, hwnd: isize, limits: &UiaLimits) -> UiaResult;
}

/// Abstract tree access so traversal/limits can be tested without COM.
pub trait TreeReader {
    type Node;
    fn read(&self, node: &Self::Node, depth: u32) -> UiNode;
    fn children(&self, node: &Self::Node) -> Vec<Self::Node>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraverseOutcome {
    pub nodes: Vec<UiNode>,
    pub depth_truncated: bool,
    pub nodes_truncated: bool,
    pub timed_out: bool,
}

/// Depth-first traversal in document order, bounded by node cap, depth cap and time budget.
pub fn traverse<R: TreeReader>(
    reader: &R,
    root: R::Node,
    limits: &UiaLimits,
    start: Instant,
) -> TraverseOutcome {
    let limits = limits.sanitized();
    // Traversal uses half the budget so COM startup and the channel hand-off still finish
    // before the caller's hard deadline (a partial tree with timed_out=true is delivered).
    let budget = Duration::from_millis((limits.timeout_ms / 2).max(1));
    let mut out = TraverseOutcome {
        nodes: Vec::new(),
        depth_truncated: false,
        nodes_truncated: false,
        timed_out: false,
    };
    let mut stack: Vec<(R::Node, u32)> = vec![(root, 0)];
    while let Some((node, depth)) = stack.pop() {
        if out.nodes.len() >= limits.max_nodes {
            out.nodes_truncated = true;
            break;
        }
        if start.elapsed() >= budget {
            out.timed_out = true;
            break;
        }
        out.nodes.push(reader.read(&node, depth));
        if depth >= limits.max_depth {
            if !reader.children(&node).is_empty() {
                out.depth_truncated = true;
            }
            continue;
        }
        let kids = reader.children(&node);
        for kid in kids.into_iter().rev() {
            stack.push((kid, depth + 1));
        }
    }
    out
}

struct ComReader {
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
}

const MAX_SIBLINGS: usize = 4096;

impl TreeReader for ComReader {
    type Node = IUIAutomationElement;

    fn read(&self, el: &IUIAutomationElement, depth: u32) -> UiNode {
        // All reads come from the batched cache request: one round trip per element instead of
        // nine, which keeps the 100ms budget realistic on real trees.
        unsafe {
            let name = el
                .CachedName()
                .map(|b| b.display().to_string())
                .unwrap_or_default();
            let control_type = el.CachedControlType().map(|c| c.0 as u32).unwrap_or(0);
            let automation_id = el
                .CachedAutomationId()
                .map(|b| b.display().to_string())
                .unwrap_or_default();
            let rect = el
                .CachedBoundingRectangle()
                .map(|r| [r.left, r.top, r.right, r.bottom])
                .unwrap_or([0, 0, 0, 0]);
            let visible = el.CachedIsOffscreen().map(|b| !b.as_bool()).unwrap_or(false);
            let enabled = el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
            let has_invoke = el
                .GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok();
            let has_value = el
                .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .is_ok();
            let has_toggle = el
                .GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .is_ok();
            UiNode {
                depth,
                name,
                control_type,
                automation_id,
                rect,
                visible,
                enabled,
                has_invoke,
                has_value,
                has_toggle,
            }
        }
    }

    fn children(&self, el: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
        let mut out = Vec::new();
        unsafe {
            let mut cur = match self.walker.GetFirstChildElementBuildCache(el, &self.cache) {
                Ok(c) => Some(c),
                Err(_) => None,
            };
            while let Some(child) = cur {
                out.push(child.clone());
                if out.len() >= MAX_SIBLINGS {
                    break;
                }
                cur = self
                    .walker
                    .GetNextSiblingElementBuildCache(&child, &self.cache)
                    .ok();
            }
        }
        out
    }
}

fn build_cache(uia: &IUIAutomation) -> windows::core::Result<IUIAutomationCacheRequest> {
    let cache = unsafe { uia.CreateCacheRequest()? };
    unsafe {
        for pid in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsEnabledPropertyId,
        ] {
            cache.AddProperty(pid)?;
        }
        for pat in [UIA_InvokePatternId, UIA_ValuePatternId, UIA_TogglePatternId] {
            cache.AddPattern(pat)?;
        }
    }
    Ok(cache)
}

/// Real UIA source through COM.
pub struct ComUiaSource;

impl UiaSource for ComUiaSource {
    fn capture(&self, hwnd: isize, limits: &UiaLimits) -> UiaResult {
        if hwnd == 0 {
            return UiaResult::Empty;
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let initialized = hr.is_ok();
        if !initialized && hr != RPC_E_CHANGED_MODE {
            return UiaResult::Failed(format!("com_init 0x{:08X}", hr.0 as u32));
        }
        let result = unsafe { capture_inner(hwnd, limits) };
        if initialized {
            unsafe { CoUninitialize() };
        }
        result
    }
}

unsafe fn capture_inner(hwnd: isize, limits: &UiaLimits) -> UiaResult {
    let start = Instant::now();
    let uia: IUIAutomation = match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
        Ok(u) => u,
        Err(e) => return UiaResult::Failed(format!("uia_create 0x{:08X}", e.code().0 as u32)),
    };
    let cache = match build_cache(&uia) {
        Ok(c) => c,
        Err(e) => return UiaResult::Failed(format!("cache_request 0x{:08X}", e.code().0 as u32)),
    };
    let hwnd_raw = HWND(hwnd as *mut core::ffi::c_void);
    let root = match unsafe { uia.ElementFromHandleBuildCache(hwnd_raw, &cache) } {
        Ok(r) => r,
        Err(e) if e.code() == E_ACCESSDENIED => {
            return UiaResult::Denied(format!("access_denied 0x{:08X}", e.code().0 as u32))
        }
        Err(e) => {
            return UiaResult::Failed(format!("element_from_handle 0x{:08X}", e.code().0 as u32))
        }
    };
    let root_hwnd = unsafe { root.CurrentNativeWindowHandle() }
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    if root_hwnd != 0 && root_hwnd != hwnd {
        return UiaResult::Failed(format!(
            "hwnd_mismatch root=0x{:X} req=0x{:X}",
            root_hwnd, hwnd
        ));
    }
    let walker = match unsafe { uia.ControlViewWalker() } {
        Ok(w) => w,
        Err(e) => return UiaResult::Failed(format!("walker 0x{:08X}", e.code().0 as u32)),
    };
    let reader = ComReader { walker, cache };
    let t = traverse(&reader, root, limits, start);
    UiaResult::Tree(UiTree {
        hwnd,
        nodes: t.nodes,
        depth_truncated: t.depth_truncated,
        nodes_truncated: t.nodes_truncated,
        timed_out: t.timed_out,
        elapsed_us: start.elapsed().as_micros() as u64,
    })
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs UIA captures on worker threads. Only this many captures may be in flight; if a target
/// hangs, the stuck request consumes one slot and later requests fast-fail with Busy instead of
/// piling up threads.
pub struct UiaRunner {
    source: Arc<dyn UiaSource>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: usize,
}

impl UiaRunner {
    pub fn new(source: Arc<dyn UiaSource>) -> Self {
        Self {
            source,
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: 2,
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub fn request(&self, hwnd: isize, limits: UiaLimits) -> Receiver<UiaResult> {
        let (tx, rx) = mpsc::channel();
        if hwnd == 0 {
            let _ = tx.send(UiaResult::Empty);
            return rx;
        }
        let prev = self.in_flight.fetch_add(1, Ordering::SeqCst);
        if prev >= self.max_in_flight {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(UiaResult::Busy);
            return rx;
        }
        let guard = InFlightGuard(self.in_flight.clone());
        let source = self.source.clone();
        let limits = limits.sanitized();
        let spawned = std::thread::Builder::new()
            .name("handeye-uia".to_string())
            .spawn(move || {
                let _guard = guard;
                let res = source.capture(hwnd, &limits);
                let _ = tx.send(res);
            });
        if spawned.is_err() {
            // closure (and its guard) already dropped, slot released; channel closed.
        }
        rx
    }
}

/// Non-blocking receive helper.
pub fn poll_result<T>(rx: &Receiver<T>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(v) => Some(Ok(v)),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err("worker_dropped".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct FakeNode {
        name: &'static str,
        children: Vec<FakeNode>,
    }

    struct FakeReader;

    impl TreeReader for FakeReader {
        type Node = FakeNode;
        fn read(&self, node: &FakeNode, depth: u32) -> UiNode {
            UiNode {
                depth,
                name: node.name.to_string(),
                control_type: 50000,
                automation_id: String::new(),
                rect: [0, 0, 10, 10],
                visible: true,
                enabled: true,
                has_invoke: false,
                has_value: false,
                has_toggle: false,
            }
        }
        fn children(&self, node: &FakeNode) -> Vec<FakeNode> {
            node.children.clone()
        }
    }

    fn sample_tree() -> FakeNode {
        FakeNode {
            name: "root",
            children: vec![
                FakeNode {
                    name: "a",
                    children: vec![FakeNode {
                        name: "a1",
                        children: vec![FakeNode {
                            name: "a1x",
                            children: vec![],
                        }],
                    }],
                },
                FakeNode {
                    name: "b",
                    children: vec![FakeNode {
                        name: "b1",
                        children: vec![],
                    }],
                },
                FakeNode {
                    name: "c",
                    children: vec![],
                },
            ],
        }
    }

    #[test]
    fn defaults_match_contract() {
        let l = UiaLimits::default();
        assert_eq!(l.max_depth, 6);
        assert_eq!(l.max_nodes, 200);
        assert_eq!(l.timeout_ms, 100);
    }

    #[test]
    fn limits_are_configurable_and_clamped() {
        let l = UiaLimits {
            max_depth: 2,
            max_nodes: 3,
            timeout_ms: 0,
        }
        .sanitized();
        assert_eq!(l.max_depth, 2);
        assert_eq!(l.max_nodes, 3);
        assert_eq!(l.timeout_ms, 1);

        // env overrides
        std::env::set_var("HANDEYE_UIA_MAX_DEPTH", "3");
        std::env::set_var("HANDEYE_UIA_MAX_NODES", "50");
        std::env::set_var("HANDEYE_UIA_TIMEOUT_MS", "80");
        let e = UiaLimits::from_env();
        std::env::remove_var("HANDEYE_UIA_MAX_DEPTH");
        std::env::remove_var("HANDEYE_UIA_MAX_NODES");
        std::env::remove_var("HANDEYE_UIA_TIMEOUT_MS");
        assert_eq!((e.max_depth, e.max_nodes, e.timeout_ms), (3, 50, 80));
    }

    #[test]
    fn depth_limit_effective_in_document_order() {
        let reader = FakeReader;
        let shallow = traverse(
            &reader,
            sample_tree(),
            &UiaLimits {
                max_depth: 1,
                max_nodes: 200,
                timeout_ms: 1000,
            },
            Instant::now(),
        );
        let names: Vec<&str> = shallow.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["root", "a", "b", "c"]);
        assert!(shallow.depth_truncated);
        assert!(!shallow.nodes_truncated);
        assert!(shallow.nodes.iter().all(|n| n.depth <= 1));

        let deeper = traverse(
            &reader,
            sample_tree(),
            &UiaLimits {
                max_depth: 3,
                max_nodes: 200,
                timeout_ms: 1000,
            },
            Instant::now(),
        );
        let names: Vec<&str> = deeper.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["root", "a", "a1", "a1x", "b", "b1", "c"]);
        assert!(!deeper.depth_truncated);
    }

    #[test]
    fn node_cap_effective() {
        let reader = FakeReader;
        let out = traverse(
            &reader,
            sample_tree(),
            &UiaLimits {
                max_depth: 6,
                max_nodes: 3,
                timeout_ms: 1000,
            },
            Instant::now(),
        );
        assert_eq!(out.nodes.len(), 3);
        assert!(out.nodes_truncated);
        assert_eq!(
            out.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            vec!["root", "a", "a1"]
        );
    }

    #[test]
    fn time_budget_stops_traversal() {
        let reader = FakeReader;
        // deadline already in the past: only the time check can stop it
        let start = Instant::now() - Duration::from_millis(50);
        let out = traverse(
            &reader,
            sample_tree(),
            &UiaLimits {
                max_depth: 6,
                max_nodes: 200,
                timeout_ms: 10,
            },
            start,
        );
        assert!(out.timed_out);
        assert!(out.nodes.is_empty());
    }
}
