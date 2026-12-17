//! Windows UI Automation reader for idea #1: the foreground window's
//! controls (`targets::Controls`), and the control under a point (for the
//! risk check, idea #5). Read-only: nothing here invokes, focuses or types.
//!
//! One cached request per node (Name, ControlType, BoundingRectangle,
//! IsEnabled, HasKeyboardFocus, IsOffscreen, IsPassword, and the Value,
//! Toggle and SelectionItem patterns), children found with
//! `FindAllBuildCache(TreeScope_Children)`, under a node budget and a time
//! budget: a busy app cannot stall a round.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

use crate::targets::{self, Control, Controls};

thread_local! {
    static UIA: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
}

/// The thread's UI Automation client (COM is set up on first use).
fn automation() -> Result<IUIAutomation, String> {
    UIA.with(|cell| {
        if let Some(a) = cell.borrow().as_ref() {
            return Ok(a.clone());
        }
        // S_FALSE (already set up) and RPC_E_CHANGED_MODE (set up otherwise
        // by someone else) both leave COM usable on this thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let a: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("UI Automation: {e}"))?;
        *cell.borrow_mut() = Some(a.clone());
        Ok(a)
    })
}

fn cache_request(a: &IUIAutomation) -> windows::core::Result<IUIAutomationCacheRequest> {
    unsafe {
        let c = a.CreateCacheRequest()?;
        for p in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            // Caching a pattern does not cache its properties: without these
            // CachedValue/CachedToggleState/CachedIsSelected come back empty
            // (found by `--probe controls`, 2026-12-17: "Remember me" read
            // unchecked-unknown, "Title" with no value).
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
        ] {
            c.AddProperty(p)?;
        }
        for p in [UIA_ValuePatternId, UIA_TogglePatternId, UIA_SelectionItemPatternId] {
            c.AddPattern(p)?;
        }
        Ok(c)
    }
}

/// One node as a control, when it is one worth naming.
fn control_of(e: &IUIAutomationElement) -> Option<Control> {
    unsafe {
        let role = targets::role_of(e.CachedControlType().ok()?.0);
        let name = targets::clean(&e.CachedName().map(|b| b.to_string()).unwrap_or_default(), 80);
        let r = e.CachedBoundingRectangle().ok()?;
        let enabled = e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
        let focused = e.CachedHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false);
        let offscreen = e.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(true);
        if !targets::keep(role, &name, (r.left, r.top, r.right, r.bottom), enabled, focused, offscreen) {
            return None;
        }
        let role = role?;
        let password = e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true);
        let value = (targets::has_value(role) && !password)
            .then(|| e.GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok())
            .flatten()
            .and_then(|p| p.CachedValue().ok())
            .map(|v| targets::clean(&v.to_string(), 80));
        let checked = match role {
            "checkbox" => e
                .GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .ok()
                .and_then(|p| p.CachedToggleState().ok())
                .map(|s| s == ToggleState_On),
            "radio" | "tab" | "listitem" | "treeitem" => e
                .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                .ok()
                .and_then(|p| p.CachedIsSelected().ok())
                .map(|b| b.as_bool()),
            _ => None,
        };
        Some(Control { role, name, value, checked, focused, left: r.left, top: r.top, right: r.right, bottom: r.bottom })
    }
}

/// The foreground window's controls, reading at most `max_nodes` nodes and
/// for at most `budget`.
pub fn foreground_controls(max_nodes: usize, budget: Duration) -> Result<Controls, String> {
    let hwnd: HWND = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return Ok(Controls { note: "no foreground window".into(), ..Default::default() });
    }
    window_controls(hwnd.0 as isize, max_nodes, budget)
}

/// Any top-level window's controls (the probe reads its own fixture's).
pub fn window_controls(hwnd: isize, max_nodes: usize, budget: Duration) -> Result<Controls, String> {
    let started = Instant::now();
    let a = automation()?;
    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    let mut title = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut title) };
    let window = targets::clean(&String::from_utf16_lossy(&title[..n.max(0) as usize]), 120);
    let cache = cache_request(&a).map_err(|e| format!("UI Automation cache: {e}"))?;
    let view = unsafe { a.ControlViewCondition() }.map_err(|e| format!("UI Automation view: {e}"))?;
    let root = unsafe { a.ElementFromHandleBuildCache(hwnd, &cache) }.map_err(|e| format!("UI Automation window: {e}"))?;
    let mut items = Vec::new();
    let mut stack = vec![root];
    let mut visited = 0usize;
    let mut note = String::new();
    while let Some(e) = stack.pop() {
        if visited >= max_nodes {
            note = format!("stopped at the {max_nodes}-node budget");
            break;
        }
        if started.elapsed() >= budget {
            note = format!("stopped at the {} ms budget", budget.as_millis());
            break;
        }
        visited += 1;
        if let Some(c) = control_of(&e) {
            items.push(c);
        }
        // An offscreen container's children are offscreen too.
        if unsafe { e.CachedIsOffscreen() }.map(|b| b.as_bool()).unwrap_or(false) {
            continue;
        }
        let Ok(children) = (unsafe { e.FindAllBuildCache(TreeScope_Children, &view, &cache) }) else { continue };
        let len = unsafe { children.Length() }.unwrap_or(0);
        // Reversed onto the stack, so the walk reads in document order.
        for i in (0..len).rev() {
            if let Ok(child) = unsafe { children.GetElement(i) } {
                stack.push(child);
            }
        }
    }
    Ok(Controls { window, items, visited, note, ms: started.elapsed().as_millis() as u64 })
}

/// The control at a desktop point, as (role, name): what a click there would
/// hit. Any element type, named or not; `None` when UI Automation has none.
pub fn control_at(x: i32, y: i32) -> Option<(String, String)> {
    let a = automation().ok()?;
    let e = unsafe { a.ElementFromPoint(POINT { x, y }) }.ok()?;
    let name = targets::clean(&unsafe { e.CurrentName() }.map(|b| b.to_string()).unwrap_or_default(), 80);
    let kind = unsafe { e.CurrentControlType() }.ok()?.0;
    let role = targets::role_of(kind).unwrap_or("other").to_string();
    Some((role, name))
}
