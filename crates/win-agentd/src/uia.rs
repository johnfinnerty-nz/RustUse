#![allow(non_upper_case_globals)]

use crate::overlay::OverlayController;
use crate::safety::SafetyGuard;
use crate::win_ops::{get_window_class, inspect_single_window, resolve_target_window};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use win_agent_proto::{AgentError, ErrorCode, FrameMeta, PointI32, RectI32, UiaElementInfo};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded,
    ExpandCollapseState_LeafNode, ExpandCollapseState_PartiallyExpanded, IUIAutomation,
    IUIAutomation6, IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement, ToggleState_Indeterminate,
    ToggleState_Off, ToggleState_On, TreeScope_Descendants, TreeScope_Element,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
    UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_HasKeyboardFocusPropertyId, UIA_HyperlinkControlTypeId, UIA_InvokePatternId,
    UIA_IsControlElementPropertyId, UIA_IsEnabledPropertyId, UIA_IsKeyboardFocusablePropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_IsTextEditPatternAvailablePropertyId,
    UIA_IsTextPatternAvailablePropertyId, UIA_IsValuePatternAvailablePropertyId,
    UIA_LegacyIAccessiblePatternId,
    UIA_ListItemControlTypeId, UIA_LocalizedControlTypePropertyId, UIA_MenuItemControlTypeId,
    UIA_NamePropertyId, UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
    UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId,
    UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_TreeItemControlTypeId,
    UIA_ValuePatternId, UIA_ValueValuePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetDlgCtrlID, GetForegroundWindow, GetParent, SendMessageW, WM_COMMAND,
};
use windows::core::{BSTR, Interface, VARIANT};

pub enum UiaPatternResult {
    Done(serde_json::Value),
    FallbackTypeAt { center: PointI32 },
    FallbackClickAt { center: PointI32 },
}

enum UiaCommand {
    QueryWindow {
        hwnd: u64,
        max_elements: usize,
        frame_meta: Option<FrameMeta>,
        reply: Sender<Result<Vec<UiaElementInfo>, AgentError>>,
    },
    MatchElement {
        hwnd: u64,
        text: Option<String>,
        role: Option<String>,
        reply: Sender<Result<Option<UiaElementInfo>, AgentError>>,
    },
    CheckFocusedTextInput {
        reply: Sender<Result<Option<serde_json::Value>, AgentError>>,
    },
    PatternOp {
        op: String,
        ref_id: String,
        text: Option<String>,
        delta_x: i32,
        delta_y: i32,
        reply: Sender<Result<UiaPatternResult, AgentError>>,
    },
}

struct UiaWorkerInner {
    tx: Option<Sender<UiaCommand>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for UiaWorkerInner {
    fn drop(&mut self) {
        let _ = self.tx.take();
        if let Some(h) = self.handle.take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

#[derive(Clone)]
pub struct UiaEngine {
    inner: Arc<UiaWorkerInner>,
    guard: SafetyGuard,
}

impl UiaEngine {
    pub fn start(guard: SafetyGuard, overlay: OverlayController) -> Self {
        let (tx, rx) = mpsc::channel::<UiaCommand>();
        let worker_guard = guard.clone();
        let handle = std::thread::Builder::new()
            .name("win-agent-uia-mta".to_string())
            .spawn(move || run_uia_mta_worker(rx, worker_guard, overlay))
            .expect("failed to spawn MTA UIA worker thread");
        Self {
            inner: Arc::new(UiaWorkerInner {
                tx: Some(tx),
                handle: Some(handle),
            }),
            guard,
        }
    }

    pub fn query_target(
        &self,
        hwnd: Option<u64>,
        title_match: Option<&str>,
        max_elements: usize,
        frame_meta: Option<FrameMeta>,
    ) -> Result<Vec<UiaElementInfo>, AgentError> {
        let win = resolve_target_window(hwnd, title_match, &self.guard)?;
        if win.is_denied || self.guard.is_window_denied(&win.process_name, &win.title) {
            return Err(AgentError::new(
                ErrorCode::DeniedSensitiveWindow,
                format!("Blocked UIA inspection of sensitive window '{}'", win.title),
            ));
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?
            .send(UiaCommand::QueryWindow {
                hwnd: win.hwnd,
                max_elements: max_elements.clamp(1, 1500),
                frame_meta,
                reply: reply_tx,
            })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker dropped response"))?
    }

    pub fn find_matching_element(
        &self,
        window_title: Option<&str>,
        text: Option<String>,
        role: Option<String>,
    ) -> Result<Option<UiaElementInfo>, AgentError> {
        let win = resolve_target_window(None, window_title, &self.guard)?;
        if win.is_denied || self.guard.is_window_denied(&win.process_name, &win.title) {
            return Err(AgentError::new(
                ErrorCode::DeniedSensitiveWindow,
                format!("Blocked UIA query on sensitive window '{}'", win.title),
            ));
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?
            .send(UiaCommand::MatchElement {
                hwnd: win.hwnd,
                text,
                role,
                reply: reply_tx,
            })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker dropped response"))?
    }

    pub fn focused_is_text_input(&self) -> Result<Option<serde_json::Value>, AgentError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?
            .send(UiaCommand::CheckFocusedTextInput { reply: reply_tx })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker dropped response"))?
    }

    pub fn execute_pattern(
        &self,
        op: &str,
        ref_id: &str,
        text: Option<String>,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<UiaPatternResult, AgentError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?
            .send(UiaCommand::PatternOp {
                op: op.to_string(),
                ref_id: ref_id.to_string(),
                text,
                delta_x,
                delta_y,
                reply: reply_tx,
            })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "UIA worker dropped response"))?
    }
}

struct StoredRef {
    hwnd: u64,
    center: PointI32,
    element: IUIAutomationElement,
}

struct UiaWorkerState {
    uia: IUIAutomation,
    cache_req: IUIAutomationCacheRequest,
    base_cond: IUIAutomationCondition,
    next_ref_num: u64,
    refs: HashMap<String, StoredRef>,
    ref_order: Vec<String>,
    guard: SafetyGuard,
    overlay: OverlayController,
}

fn create_uia_instance() -> Result<IUIAutomation, String> {
    unsafe {
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?;

        if let Ok(uia6) = uia.cast::<IUIAutomation6>() {
            let _ = uia6.SetConnectionTimeout(1000);
            let _ = uia6.SetTransactionTimeout(1500);
        }
        Ok(uia)
    }
}

fn build_cache_and_condition(
    uia: &IUIAutomation,
) -> Result<(IUIAutomationCacheRequest, IUIAutomationCondition), String> {
    unsafe {
        let cr = uia
            .CreateCacheRequest()
            .map_err(|e| format!("CreateCacheRequest failed: {e}"))?;
        cr.SetTreeScope(TreeScope_Element)
            .map_err(|e| format!("SetTreeScope failed: {e}"))?;

        for prop in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_LocalizedControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
        ] {
            let _ = cr.AddProperty(prop);
        }

        let c_ctrl = uia
            .CreatePropertyCondition(UIA_IsControlElementPropertyId, &VARIANT::from(true))
            .map_err(|e| format!("CreatePropertyCondition(IsControl) failed: {e}"))?;
        let c_en = uia
            .CreatePropertyCondition(UIA_IsEnabledPropertyId, &VARIANT::from(true))
            .map_err(|e| format!("CreatePropertyCondition(IsEnabled) failed: {e}"))?;
        let c_on = uia
            .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))
            .map_err(|e| format!("CreatePropertyCondition(IsOffscreen) failed: {e}"))?;

        let c12 = uia
            .CreateAndCondition(&c_ctrl, &c_en)
            .map_err(|e| format!("CreateAndCondition 1 failed: {e}"))?;
        let cond = uia
            .CreateAndCondition(&c12, &c_on)
            .map_err(|e| format!("CreateAndCondition 2 failed: {e}"))?;

        Ok((cr, cond))
    }
}

fn role_for_control_type(ct: i32) -> (&'static str, bool) {
    match windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID(ct) {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => ("button", true),
        UIA_EditControlTypeId => ("edit", true),
        UIA_CheckBoxControlTypeId => ("checkbox", true),
        UIA_RadioButtonControlTypeId => ("radio", true),
        UIA_ComboBoxControlTypeId => ("combobox", true),
        UIA_ListItemControlTypeId => ("listitem", true),
        UIA_MenuItemControlTypeId => ("menuitem", true),
        UIA_TabItemControlTypeId => ("tab", true),
        UIA_HyperlinkControlTypeId => ("link", true),
        UIA_TreeItemControlTypeId => ("treeitem", true),
        UIA_DataItemControlTypeId => ("dataitem", true),
        UIA_SliderControlTypeId | UIA_SpinnerControlTypeId => ("slider", true),
        UIA_DocumentControlTypeId => ("document", true),
        UIA_ScrollBarControlTypeId => ("scrollbar", true),
        _ => ("other", false),
    }
}

fn map_virtual_to_image_point(pt: PointI32, meta: &FrameMeta) -> Option<PointI32> {
    if !meta.virtual_rect.contains_point(pt) || meta.virtual_rect.is_empty() {
        return None;
    }
    let rx = (pt.x - meta.virtual_rect.left) as f64 / meta.virtual_rect.width().max(1) as f64;
    let ry = (pt.y - meta.virtual_rect.top) as f64 / meta.virtual_rect.height().max(1) as f64;
    Some(PointI32 {
        x: (rx * meta.image_width as f64).round() as i32,
        y: (ry * meta.image_height as f64).round() as i32,
    })
}

impl UiaWorkerState {
    fn store_ref(&mut self, hwnd: u64, center: PointI32, element: IUIAutomationElement) -> String {
        if self.ref_order.len() >= 2000 {
            let drain_count = 500;
            for old_key in self.ref_order.drain(..drain_count) {
                self.refs.remove(&old_key);
            }
        }
        let id = format!("e{}", self.next_ref_num);
        self.next_ref_num += 1;
        self.ref_order.push(id.clone());
        self.refs.insert(
            id.clone(),
            StoredRef {
                hwnd,
                center,
                element,
            },
        );
        id
    }

    fn query_hwnd(
        &mut self,
        hwnd: u64,
        max_elements: usize,
        frame_meta: Option<&FrameMeta>,
    ) -> Result<Vec<UiaElementInfo>, AgentError> {
        unsafe {
            let root = self
                .uia
                .ElementFromHandle(HWND(hwnd as usize as *mut _))
                .map_err(|e| {
                    AgentError::new(
                        ErrorCode::TargetNotFound,
                        format!("UIA ElementFromHandle({hwnd:#x}) failed: {e}"),
                    )
                })?;

            let win_rect = root
                .CurrentBoundingRectangle()
                .map(|r| RectI32::new(r.left, r.top, r.right, r.bottom))
                .unwrap_or_else(|_| RectI32::new(-32000, -32000, 32000, 32000));

            let arr = root
                .FindAllBuildCache(TreeScope_Descendants, &self.base_cond, &self.cache_req)
                .map_err(|e| {
                    AgentError::new(
                        ErrorCode::InternalError,
                        format!("UIA FindAllBuildCache failed: {e}"),
                    )
                })?;

            let total = arr.Length().unwrap_or(0).max(0) as usize;
            let mut results = Vec::with_capacity(total.min(max_elements));

            for i in 0..total {
                if results.len() >= max_elements {
                    break;
                }
                let Ok(el) = arr.GetElement(i as i32) else {
                    continue;
                };
                let ct_id = el.CachedControlType().map(|c| c.0).unwrap_or(0);
                let (role, is_primary_interactive) = role_for_control_type(ct_id);
                let kb_focusable = el.CachedIsKeyboardFocusable().map(|b| b.as_bool()).unwrap_or(false);
                if !is_primary_interactive && !kb_focusable {
                    continue;
                }

                let Ok(raw_rc) = el.CachedBoundingRectangle() else {
                    continue;
                };
                let elem_rc = RectI32::new(raw_rc.left, raw_rc.top, raw_rc.right, raw_rc.bottom)
                    .intersect(win_rect);
                if elem_rc.is_empty() {
                    continue;
                }

                let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
                let auto_id = el
                    .CachedAutomationId()
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                if !is_primary_interactive && name.trim().is_empty() && auto_id.trim().is_empty() {
                    continue;
                }

                let raw_ct = el
                    .CachedLocalizedControlType()
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                let control_type = if raw_ct.eq_ignore_ascii_case(role) {
                    String::new()
                } else {
                    raw_ct
                };
                let focused = el
                    .CachedHasKeyboardFocus()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let is_password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);

                let value = if is_password {
                    None
                } else {
                    el.GetCachedPropertyValue(UIA_ValueValuePropertyId)
                        .ok()
                        .and_then(|v| {
                            let s = v.to_string();
                            if s.is_empty() { None } else { Some(s) }
                        })
                };

                let toggle_state = el
                    .GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId)
                    .ok()
                    .and_then(|v| i32::try_from(&v).ok())
                    .and_then(|st| match windows::Win32::UI::Accessibility::ToggleState(st) {
                        ToggleState_On => Some("on".to_string()),
                        ToggleState_Off => Some("off".to_string()),
                        ToggleState_Indeterminate if role == "checkbox" => {
                            Some("indeterminate".to_string())
                        }
                        _ => None,
                    });

                let expand_state = el
                    .GetCachedPropertyValue(UIA_ExpandCollapseExpandCollapseStatePropertyId)
                    .ok()
                    .and_then(|v| i32::try_from(&v).ok())
                    .and_then(|st| {
                        match windows::Win32::UI::Accessibility::ExpandCollapseState(st) {
                            ExpandCollapseState_Expanded => Some("expanded".to_string()),
                            ExpandCollapseState_Collapsed => Some("collapsed".to_string()),
                            ExpandCollapseState_PartiallyExpanded => Some("partial".to_string()),
                            ExpandCollapseState_LeafNode => None,
                            _ => None,
                        }
                    });

                let center = elem_rc.center();
                let image_center = frame_meta.and_then(|fm| map_virtual_to_image_point(center, fm));
                let ref_id = self.store_ref(hwnd, center, el);

                results.push(UiaElementInfo {
                    ref_id,
                    role: role.to_string(),
                    control_type,
                    name: name.trim().to_string(),
                    automation_id: auto_id,
                    rect: elem_rc,
                    center,
                    image_center,
                    focused,
                    value,
                    toggle_state,
                    expand_state,
                    is_password,
                });
            }

            Ok(results)
        }
    }

    fn build_role_condition(&self, role_hint: &str) -> Option<IUIAutomationCondition> {
        let r = role_hint.trim().to_ascii_lowercase();
        unsafe {
            match r.as_str() {
                "button" => {
                    let c1 = self
                        .uia
                        .CreatePropertyCondition(
                            UIA_ControlTypePropertyId,
                            &VARIANT::from(UIA_ButtonControlTypeId.0),
                        )
                        .ok()?;
                    let c2 = self
                        .uia
                        .CreatePropertyCondition(
                            UIA_ControlTypePropertyId,
                            &VARIANT::from(UIA_SplitButtonControlTypeId.0),
                        )
                        .ok()?;
                    self.uia.CreateOrCondition(&c1, &c2).ok()
                }
                "edit" | "textbox" | "text box" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_EditControlTypeId.0),
                    )
                    .ok(),
                "checkbox" | "check box" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_CheckBoxControlTypeId.0),
                    )
                    .ok(),
                "radio" | "radio button" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_RadioButtonControlTypeId.0),
                    )
                    .ok(),
                "combobox" | "combo box" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_ComboBoxControlTypeId.0),
                    )
                    .ok(),
                "menuitem" | "menu item" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_MenuItemControlTypeId.0),
                    )
                    .ok(),
                "tab" | "tab item" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_TabItemControlTypeId.0),
                    )
                    .ok(),
                "listitem" | "list item" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_ListItemControlTypeId.0),
                    )
                    .ok(),
                "link" | "hyperlink" => self
                    .uia
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_HyperlinkControlTypeId.0),
                    )
                    .ok(),
                _ => None,
            }
        }
    }

    fn match_hwnd(
        &mut self,
        hwnd: u64,
        text: Option<&str>,
        role: Option<&str>,
    ) -> Result<Option<UiaElementInfo>, AgentError> {
        unsafe {
            let root = self
                .uia
                .ElementFromHandle(HWND(hwnd as usize as *mut _))
                .map_err(|e| {
                    AgentError::new(
                        ErrorCode::TargetNotFound,
                        format!("UIA ElementFromHandle({hwnd:#x}) failed: {e}"),
                    )
                })?;

            let win_rect = root
                .CurrentBoundingRectangle()
                .map(|r| RectI32::new(r.left, r.top, r.right, r.bottom))
                .unwrap_or_else(|_| RectI32::new(-32000, -32000, 32000, 32000));

            let cond = match role.and_then(|r| self.build_role_condition(r)) {
                Some(rc) => self
                    .uia
                    .CreateAndCondition(&self.base_cond, &rc)
                    .unwrap_or_else(|_| self.base_cond.clone()),
                None => self.base_cond.clone(),
            };

            let arr = root
                .FindAllBuildCache(TreeScope_Descendants, &cond, &self.cache_req)
                .map_err(|e| {
                    AgentError::new(
                        ErrorCode::InternalError,
                        format!("UIA FindAllBuildCache(match) failed: {e}"),
                    )
                })?;

            let text_lc = text.map(str::to_ascii_lowercase);
            let role_lc = role.map(str::to_ascii_lowercase);
            let total = arr.Length().unwrap_or(0).max(0) as usize;

            for i in 0..total {
                let Ok(el) = arr.GetElement(i as i32) else {
                    continue;
                };
                let ct_id = el.CachedControlType().map(|c| c.0).unwrap_or(0);
                let (el_role, is_primary_interactive) = role_for_control_type(ct_id);
                let kb_focusable = el
                    .CachedIsKeyboardFocusable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if !is_primary_interactive && !kb_focusable {
                    continue;
                }

                let raw_ct = el
                    .CachedLocalizedControlType()
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                if let Some(ref r) = role_lc {
                    let role_match = el_role.to_ascii_lowercase().contains(r)
                        || raw_ct.to_ascii_lowercase().contains(r);
                    if !role_match {
                        continue;
                    }
                }

                let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
                let auto_id = el
                    .CachedAutomationId()
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                let is_password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);
                let value = if is_password {
                    None
                } else {
                    el.GetCachedPropertyValue(UIA_ValueValuePropertyId)
                        .ok()
                        .and_then(|v| {
                            let s = v.to_string();
                            if s.is_empty() { None } else { Some(s) }
                        })
                };

                if let Some(ref t) = text_lc {
                    let text_match = name.to_ascii_lowercase().contains(t)
                        || auto_id.to_ascii_lowercase().contains(t)
                        || value
                            .as_deref()
                            .map(|v| v.to_ascii_lowercase().contains(t))
                            .unwrap_or(false);
                    if !text_match {
                        continue;
                    }
                }

                let Ok(raw_rc) = el.CachedBoundingRectangle() else {
                    continue;
                };
                let elem_rc = RectI32::new(raw_rc.left, raw_rc.top, raw_rc.right, raw_rc.bottom)
                    .intersect(win_rect);
                if elem_rc.is_empty() {
                    continue;
                }

                let control_type = if raw_ct.eq_ignore_ascii_case(el_role) {
                    String::new()
                } else {
                    raw_ct
                };
                let focused = el
                    .CachedHasKeyboardFocus()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let toggle_state = el
                    .GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId)
                    .ok()
                    .and_then(|v| i32::try_from(&v).ok())
                    .and_then(|st| match windows::Win32::UI::Accessibility::ToggleState(st) {
                        ToggleState_On => Some("on".to_string()),
                        ToggleState_Off => Some("off".to_string()),
                        ToggleState_Indeterminate if el_role == "checkbox" => {
                            Some("indeterminate".to_string())
                        }
                        _ => None,
                    });
                let expand_state = el
                    .GetCachedPropertyValue(UIA_ExpandCollapseExpandCollapseStatePropertyId)
                    .ok()
                    .and_then(|v| i32::try_from(&v).ok())
                    .and_then(|st| {
                        match windows::Win32::UI::Accessibility::ExpandCollapseState(st) {
                            ExpandCollapseState_Expanded => Some("expanded".to_string()),
                            ExpandCollapseState_Collapsed => Some("collapsed".to_string()),
                            ExpandCollapseState_PartiallyExpanded => Some("partial".to_string()),
                            _ => None,
                        }
                    });

                let center = elem_rc.center();
                let ref_id = self.store_ref(hwnd, center, el);
                return Ok(Some(UiaElementInfo {
                    ref_id,
                    role: el_role.to_string(),
                    control_type,
                    name: name.trim().to_string(),
                    automation_id: auto_id,
                    rect: elem_rc,
                    center,
                    image_center: None,
                    focused,
                    value,
                    toggle_state,
                    expand_state,
                    is_password,
                }));
            }

            Ok(None)
        }
    }

    fn check_focused_text_input(&self) -> Result<Option<serde_json::Value>, AgentError> {
        unsafe {
            let Ok(el) = self.uia.GetFocusedElement() else {
                return Ok(None);
            };
            let ct_id = el.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let ct = windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID(ct_id);
            let (role, _) = role_for_control_type(ct_id);

            let value_readonly = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
                .and_then(|vp| vp.CurrentIsReadOnly().ok())
                .map(|b| b.as_bool());
            if value_readonly == Some(true) {
                return Ok(None);
            }

            let prop_bool = |pid| -> bool {
                el.GetCurrentPropertyValue(pid)
                    .ok()
                    .and_then(|v| bool::try_from(&v).ok())
                    .unwrap_or(false)
            };
            let has_text_edit = prop_bool(UIA_IsTextEditPatternAvailablePropertyId);
            let has_text_pattern = prop_bool(UIA_IsTextPatternAvailablePropertyId);
            let has_value_pattern = prop_bool(UIA_IsValuePatternAvailablePropertyId);

            let is_ready = ct == UIA_EditControlTypeId
                || has_text_edit
                || (ct == UIA_ComboBoxControlTypeId && value_readonly == Some(false))
                || (has_text_pattern && has_value_pattern && value_readonly == Some(false));
            if !is_ready {
                return Ok(None);
            }

            let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            let auto_id = el
                .CurrentAutomationId()
                .map(|b| b.to_string())
                .unwrap_or_default();

            Ok(Some(serde_json::json!({
                "source": "uia_focused",
                "role": role,
                "name": name.trim(),
                "automation_id": auto_id,
                "has_text_edit_pattern": has_text_edit,
                "has_text_pattern": has_text_pattern
            })))
        }
    }

    fn execute_pattern_op(
        &mut self,
        op: &str,
        ref_id: &str,
        text: Option<&str>,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<UiaPatternResult, AgentError> {
        let Some(stored) = self.refs.get(ref_id) else {
            return Err(AgentError::new(
                ErrorCode::StaleElementRef,
                format!("Unknown or expired UIA ref_id '{ref_id}'. Call observe(uia=true) first."),
            ));
        };

        let fg = unsafe { GetForegroundWindow() };
        if let Some(win_info) = inspect_single_window(HWND(stored.hwnd as usize as *mut _), fg, &self.guard) {
            self.guard.validate_target_window(&win_info)?;
        }

        let el = stored.element.clone();
        let center = stored.center;

        unsafe {
            match op {
                "uia_focus" => {
                    el.SetFocus().map_err(|e| {
                        AgentError::new(ErrorCode::InternalError, format!("UIA SetFocus failed: {e}"))
                    })?;
                    Ok(UiaPatternResult::Done(serde_json::json!({ "ok": true, "ref_id": ref_id })))
                }
                "uia_invoke" => {
                    let _ = el.SetFocus();
                    if let Ok(inv) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                        inv.Invoke().map_err(|e| {
                            AgentError::new(ErrorCode::InternalError, format!("InvokePattern::Invoke failed: {e}"))
                        })?;
                        return Ok(UiaPatternResult::Done(serde_json::json!({
                            "ok": true,
                            "ref_id": ref_id,
                            "pattern": "InvokePattern"
                        })));
                    }
                    if let Ok(leg) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) {
                        if leg.DoDefaultAction().is_ok() {
                            return Ok(UiaPatternResult::Done(serde_json::json!({
                                "ok": true,
                                "ref_id": ref_id,
                                "pattern": "LegacyIAccessible.DoDefaultAction"
                            })));
                        }
                    }
                    if let Ok(sel) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
                        if sel.Select().is_ok() {
                            return Ok(UiaPatternResult::Done(serde_json::json!({
                                "ok": true,
                                "ref_id": ref_id,
                                "pattern": "SelectionItemPattern.Select"
                            })));
                        }
                    }
                    if let Ok(tog) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
                        if tog.Toggle().is_ok() {
                            return Ok(UiaPatternResult::Done(serde_json::json!({
                                "ok": true,
                                "ref_id": ref_id,
                                "pattern": "TogglePattern.Toggle"
                            })));
                        }
                    }
                    Ok(UiaPatternResult::FallbackClickAt { center })
                }
                "uia_set_value" => {
                    let val_str = text.unwrap_or("");
                    let _ = el.SetFocus();
                    if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                        if vp.SetValue(&BSTR::from(val_str)).is_ok() {
                            return Ok(UiaPatternResult::Done(serde_json::json!({
                                "ok": true,
                                "ref_id": ref_id,
                                "pattern": "ValuePattern"
                            })));
                        }
                    }
                    if let Ok(leg) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) {
                        if leg.SetValue(&BSTR::from(val_str)).is_ok() {
                            return Ok(UiaPatternResult::Done(serde_json::json!({
                                "ok": true,
                                "ref_id": ref_id,
                                "pattern": "LegacyIAccessible.SetValue"
                            })));
                        }
                    }
                    // Automatic fast SendInput fallback for custom web/Electron inputs lacking ValuePattern
                    Ok(UiaPatternResult::FallbackTypeAt { center })
                }
                "uia_toggle" => {
                    let tog = el
                        .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                        .map_err(|e| {
                            AgentError::new(
                                ErrorCode::InvalidArgument,
                                format!("Element '{ref_id}' does not support TogglePattern: {e}"),
                            )
                        })?;
                    let before = tog.CurrentToggleState().map(|s| s.0).unwrap_or(-1);
                    let _ = el.SetFocus();
                    tog.Toggle().map_err(|e| {
                        AgentError::new(ErrorCode::InternalError, format!("Toggle failed: {e}"))
                    })?;
                    let mut state = tog.CurrentToggleState().map(|s| s.0).unwrap_or(-1);
                    if before != -1 && state == before {
                        // Win32 BS_AUTOCHECKBOX uses BM_CLICK, which user32 drops if parent WM_ACTIVATE is still settling.
                        if let Ok(child_hwnd) = el.CurrentNativeWindowHandle() {
                            if !child_hwnd.0.is_null()
                                && get_window_class(child_hwnd).eq_ignore_ascii_case("button")
                            {
                                let next_bst: usize = if before == ToggleState_Off.0 { 1 } else { 0 };
                                let _ = SendMessageW(
                                    child_hwnd,
                                    0x00F1, // BM_SETCHECK
                                    WPARAM(next_bst),
                                    LPARAM(0),
                                );
                                if let Ok(parent) = GetParent(child_hwnd) {
                                    if !parent.0.is_null() {
                                        let ctrl_id = (GetDlgCtrlID(child_hwnd) as usize) & 0xFFFF;
                                        let _ = SendMessageW(
                                            parent,
                                            WM_COMMAND,
                                            WPARAM(ctrl_id),
                                            LPARAM(child_hwnd.0 as isize),
                                        );
                                    }
                                }
                                state = tog.CurrentToggleState().map(|s| s.0).unwrap_or(-1);
                            }
                        }
                    }
                    if before != -1 && state == before {
                        return Ok(UiaPatternResult::FallbackClickAt { center });
                    }
                    Ok(UiaPatternResult::Done(serde_json::json!({
                        "ok": true,
                        "ref_id": ref_id,
                        "toggle_state_raw": state
                    })))
                }
                "uia_select" => {
                    let _ = el.SetFocus();
                    let sel = el
                        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                        .map_err(|e| {
                            AgentError::new(
                                ErrorCode::InvalidArgument,
                                format!("Element '{ref_id}' does not support SelectionItemPattern: {e}"),
                            )
                        })?;
                    sel.Select().map_err(|e| {
                        AgentError::new(ErrorCode::InternalError, format!("Select failed: {e}"))
                    })?;
                    Ok(UiaPatternResult::Done(serde_json::json!({ "ok": true, "ref_id": ref_id })))
                }
                "uia_expand" | "uia_collapse" => {
                    let ec = el
                        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                        .map_err(|e| {
                            AgentError::new(
                                ErrorCode::InvalidArgument,
                                format!("Element '{ref_id}' does not support ExpandCollapsePattern: {e}"),
                            )
                        })?;
                    if op == "uia_expand" {
                        ec.Expand().map_err(|e| {
                            AgentError::new(ErrorCode::InternalError, format!("Expand failed: {e}"))
                        })?;
                    } else {
                        ec.Collapse().map_err(|e| {
                            AgentError::new(ErrorCode::InternalError, format!("Collapse failed: {e}"))
                        })?;
                    }
                    Ok(UiaPatternResult::Done(serde_json::json!({ "ok": true, "ref_id": ref_id, "op": op })))
                }
                "uia_scroll" => {
                    let sp = el
                        .GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                        .map_err(|e| {
                            AgentError::new(
                                ErrorCode::InvalidArgument,
                                format!("Element '{ref_id}' does not support ScrollPattern: {e}"),
                            )
                        })?;
                    let h_amt = match delta_x {
                        d if d > 1 => ScrollAmount_LargeIncrement,
                        1 => ScrollAmount_SmallIncrement,
                        -1 => ScrollAmount_SmallDecrement,
                        d if d < -1 => ScrollAmount_LargeDecrement,
                        _ => ScrollAmount_NoAmount,
                    };
                    // Convention: positive delta_y = wheel up (decrement), negative = wheel down (increment)
                    let v_amt = match delta_y {
                        d if d > 1 => ScrollAmount_LargeDecrement,
                        1 => ScrollAmount_SmallDecrement,
                        -1 => ScrollAmount_SmallIncrement,
                        d if d < -1 => ScrollAmount_LargeIncrement,
                        _ => ScrollAmount_NoAmount,
                    };
                    sp.Scroll(h_amt, v_amt).map_err(|e| {
                        AgentError::new(ErrorCode::InternalError, format!("UIA Scroll failed: {e}"))
                    })?;
                    Ok(UiaPatternResult::Done(serde_json::json!({ "ok": true, "ref_id": ref_id })))
                }
                other => Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    format!("Unsupported UIA pattern op: {other}"),
                )),
            }
        }
    }
}

fn run_uia_mta_worker(
    rx: mpsc::Receiver<UiaCommand>,
    guard: SafetyGuard,
    overlay: OverlayController,
) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    {
        let uia = match create_uia_instance() {
            Ok(u) => u,
            Err(e) => {
                tracing::error!("Failed to initialize MTA UIA worker: {e}");
                if com_ok {
                    unsafe {
                        CoUninitialize();
                    }
                }
                return;
            }
        };
        let (cache_req, base_cond) = match build_cache_and_condition(&uia) {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!("Failed to initialize UIA CacheRequest: {e}");
                if com_ok {
                    unsafe {
                        CoUninitialize();
                    }
                }
                return;
            }
        };

        let mut state = UiaWorkerState {
            uia,
            cache_req,
            base_cond,
            next_ref_num: 1,
            refs: HashMap::with_capacity(512),
            ref_order: Vec::with_capacity(512),
            guard,
            overlay,
        };

        while let Ok(cmd) = rx.recv() {
            match cmd {
                UiaCommand::QueryWindow {
                    hwnd,
                    max_elements,
                    frame_meta,
                    reply,
                } => {
                    let res = state.query_hwnd(hwnd, max_elements, frame_meta.as_ref());
                    let _ = reply.send(res);
                }
                UiaCommand::MatchElement {
                    hwnd,
                    text,
                    role,
                    reply,
                } => {
                    let res = state.match_hwnd(hwnd, text.as_deref(), role.as_deref());
                    let _ = reply.send(res);
                }
                UiaCommand::CheckFocusedTextInput { reply } => {
                    let res = state.check_focused_text_input();
                    let _ = reply.send(res);
                }
                UiaCommand::PatternOp {
                    op,
                    ref_id,
                    text,
                    delta_x,
                    delta_y,
                    reply,
                } => {
                    let target_center = state.refs.get(&ref_id).map(|s| s.center);
                    let res = state.execute_pattern_op(&op, &ref_id, text.as_deref(), delta_x, delta_y);
                    if matches!(res, Ok(UiaPatternResult::Done(_))) {
                        state.guard.bump_mutation_seq();
                        if let Some(c) = target_center {
                            state.overlay.notify_agent_cursor(c, true, false, false, false);
                        }
                    }
                    let _ = reply.send(res);
                }
            }
        }
    }
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
}
