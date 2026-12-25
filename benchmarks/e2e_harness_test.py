"""Isolated end-to-end GUI, UIA Pattern, Batch Act, QuickJS REPL, and Security Denylist test."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

from compare_vs_windows_mcp import (
    McpStdioClient,
    count_conhost_windows,
    resolve_win_agent_mcp,
    start_isolated_daemon,
)

WIN32_GUI_HELPER = r'''
import ctypes
from ctypes import wintypes
import sys

title = sys.argv[1]
user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32

WS_OVERLAPPEDWINDOW = 0x00CF0000
WS_VISIBLE = 0x10000000
WS_CHILD = 0x40000000
WS_TABSTOP = 0x00010000
ES_AUTOHSCROLL = 0x0080
BS_PUSHBUTTON = 0x0000
BS_AUTOCHECKBOX = 0x0003
WM_DESTROY = 0x0002
WM_COMMAND = 0x0111
BN_CLICKED = 0

LRESULT = ctypes.c_ssize_t
WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)

user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.DefWindowProcW.restype = LRESULT

class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ("style", wintypes.UINT),
        ("lpfnWndProc", WNDPROC),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wintypes.HINSTANCE),
        ("hIcon", wintypes.HICON),
        ("hCursor", wintypes.HANDLE),
        ("hbrBackground", wintypes.HBRUSH),
        ("lpszMenuName", wintypes.LPCWSTR),
        ("lpszClassName", wintypes.LPCWSTR),
    ]

clicks = [0]
btn_hwnd = [None]

@WNDPROC
def wnd_proc(hwnd, msg, wparam, lparam):
    if msg == WM_COMMAND:
        ctrl_id = wparam & 0xFFFF
        notif = (wparam >> 16) & 0xFFFF
        if ctrl_id == 102 and notif == BN_CLICKED:
            clicks[0] += 1
            user32.SetWindowTextW(btn_hwnd[0], f"Submit ({clicks[0]})")
            return 0
    elif msg == WM_DESTROY:
        user32.PostQuitMessage(0)
        return 0
    return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

hinst = kernel32.GetModuleHandleW(None)
cls_name = "WinAgentTestHarnessClass"
wc = WNDCLASSW(0, wnd_proc, 0, 0, hinst, None, None, wintypes.HBRUSH(6), None, cls_name)
user32.RegisterClassW(ctypes.byref(wc))

hwnd = user32.CreateWindowExW(
    0, cls_name, title, WS_OVERLAPPEDWINDOW | WS_VISIBLE,
    140, 140, 460, 260, None, None, hinst, None
)
user32.CreateWindowExW(
    0x00000200, "EDIT", "initial", WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
    24, 24, 380, 32, hwnd, wintypes.HMENU(101), hinst, None
)
btn_hwnd[0] = user32.CreateWindowExW(
    0, "BUTTON", "Submit (0)", WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
    24, 76, 160, 36, hwnd, wintypes.HMENU(102), hinst, None
)
user32.CreateWindowExW(
    0, "BUTTON", "Enable Turbo", WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX,
    210, 76, 170, 36, hwnd, wintypes.HMENU(103), hinst, None
)

msg = wintypes.MSG()
while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
    user32.TranslateMessage(ctypes.byref(msg))
    user32.DispatchMessageW(ctypes.byref(msg))
'''


def main() -> int:
    mcp_exe = resolve_win_agent_mcp()
    env_extra, daemon_proc = start_isolated_daemon(mcp_exe, "e2e")

    client = McpStdioClient(mcp_exe, env_extra)
    client.request(
        "initialize",
        {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "winagent-e2e", "version": "0.1.0"},
        },
    )
    # Warm daemon connection
    client.call_tool("window", {"action": "list"})

    conhost_before = count_conhost_windows()
    gui_proc = None
    denied_proc = None

    try:
        # 1. Spawn native Win32 test window and time event-driven wait(window_opened)
        gui_proc = subprocess.Popen(
            [sys.executable, "-c", WIN32_GUI_HELPER, "WinAgent E2E Harness"],
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        t0 = time.perf_counter()
        wait_out, _, err = client.call_tool(
            "wait",
            {"kind": "window_opened", "window_title": "WinAgent E2E Harness", "timeout_ms": 4000},
        )
        wait_ms = (time.perf_counter() - t0) * 1000
        assert not err and wait_out["ok"], f"wait failed: {wait_out}"
        print(f"[PASS] Event-driven wait(window_opened): {wait_ms:.2f} ms (daemon waited_ms={wait_out.get('waited_ms')})")

        # 2. Observe target window with WGC vision + single-IPC UIA discovery (compact default)
        t0 = time.perf_counter()
        obs_compact, imgs_compact, err = client.call_tool(
            "observe",
            {
                "scope": "window",
                "title_match": "WinAgent E2E Harness",
                "vision": True,
                "uia": True,
                "windows": False,
            },
        )
        obs_both_ms = (time.perf_counter() - t0) * 1000
        assert not err and len(imgs_compact) == 1, f"compact observe failed: {obs_compact}"
        assert obs_compact.get("uia_format") == "compact", f"expected compact default: {obs_compact}"
        assert "uia_elements" not in obs_compact, f"compact mode should omit uia_elements: {obs_compact}"
        compact_text = obs_compact.get("uia_compact", "")
        assert "edit" in compact_text and "Submit (0)" in compact_text and "Enable Turbo" in compact_text, (
            f"unexpected uia_compact text: {compact_text!r}"
        )

        obs, imgs, err = client.call_tool(
            "observe",
            {
                "scope": "window",
                "title_match": "WinAgent E2E Harness",
                "vision": True,
                "uia": True,
                "uia_format": "json",
                "windows": False,
            },
        )
        assert not err and len(imgs) == 1, f"json observe failed: {obs}"
        els = obs["uia_elements"]
        edit_el = next(e for e in els if e["role"] == "edit")
        btn_el = next(e for e in els if e["role"] == "button" and "Submit" in e["name"])
        chk_el = next(e for e in els if e["role"] == "checkbox" and "Turbo" in e["name"])
        print(
            f"[PASS] Combined WGC + UIA observe: {obs_both_ms:.2f} ms "
            f"(backend={obs_compact['frame']['backend']}, controls={len(els)}, "
            f"compact={len(compact_text)} B vs json={len(json.dumps(els))} B, "
            f"edit={edit_el['ref_id']}, btn={btn_el['ref_id']}, chk={chk_el['ref_id']})"
        )

        # 2b. Verify offline Windows.Media.Ocr on WinAgent E2E Harness
        t0 = time.perf_counter()
        obs_ocr, _, err = client.call_tool(
            "observe",
            {
                "scope": "window",
                "title_match": "WinAgent E2E Harness",
                "vision": False,
                "uia": False,
                "ocr": True,
                "windows": False,
            },
        )
        obs_ocr_ms = (time.perf_counter() - t0) * 1000
        assert not err and obs_ocr.get("ocr_format") == "compact", f"ocr observe failed: {obs_ocr}"
        ocr_compact = obs_ocr.get("ocr_compact", "")
        ocr_lc = ocr_compact.lower()
        assert "submit" in ocr_lc or "turbo" in ocr_lc, (
            f"Expected OCR to recognize 'Submit' or 'Enable Turbo', got: {ocr_compact!r}"
        )
        print(
            f"[PASS] Offline Windows.Media.Ocr observe: {obs_ocr_ms:.2f} ms "
            f"(engine={obs_ocr.get('ocr_ms')} ms, lines={obs_ocr.get('ocr_count')})"
        )

        # 3. Single-turn batched `act` (focus + uia_set_value + uia_toggle + uia_invoke + inline settled observe)
        t0 = time.perf_counter()
        act_out, act_imgs, err = client.call_tool(
            "act",
            {
                "steps": [
                    {"op": "focus_window", "title_match": "WinAgent E2E Harness"},
                    {"op": "uia_set_value", "ref_id": edit_el["ref_id"], "text": "Hello from WinAgent Batch!"},
                    {"op": "uia_toggle", "ref_id": chk_el["ref_id"]},
                    {"op": "uia_invoke", "ref_id": btn_el["ref_id"]},
                ],
                "after": {
                    "capture": "active_window",
                    "wait_settle_ms": 60,
                    "max_wait_ms": 400,
                    "uia": True,
                    "uia_format": "json",
                },
            },
        )
        act_ms = (time.perf_counter() - t0) * 1000
        assert not err and act_out["ok"] and len(act_imgs) == 1, f"act failed: {act_out}"
        after_els = act_out["after"]["uia_elements"]
        after_edit = next(e for e in after_els if e["role"] == "edit")
        after_btn = next(e for e in after_els if e["role"] == "button" and "Submit" in e["name"])
        after_chk = next(e for e in after_els if e["role"] == "checkbox" and "Turbo" in e["name"])
        assert after_edit.get("value") == "Hello from WinAgent Batch!", f"Unexpected edit value: {after_edit}"
        assert after_btn["name"] == "Submit (1)", f"Unexpected button text: {after_btn}"
        assert after_chk.get("toggle_state") == "on", f"Unexpected checkbox state: {after_chk}"
        print(
            f"[PASS] Single-turn 4-step `act` batch + inline frame-settled JPEG + UIA verify: {act_ms:.2f} ms "
            f"(1 MCP call total; edit='{after_edit['value']}', btn='{after_btn['name']}', chk='{after_chk['toggle_state']}')"
        )

        # 3b. Focus the EDIT control and verify wait(kind='caret_ready') + mutation-aware pixel/sampleRect
        _, _, err = client.call_tool(
            "act",
            {"steps": [{"op": "uia_focus", "ref_id": after_edit["ref_id"]}]},
        )
        assert not err, "uia_focus on edit control failed"
        t0 = time.perf_counter()
        caret_out, _, err = client.call_tool(
            "wait",
            {"kind": "caret_ready", "timeout_ms": 1500},
        )
        caret_ms = (time.perf_counter() - t0) * 1000
        assert not err and caret_out.get("ok"), f"wait(caret_ready) failed: {caret_out}"
        assert caret_out.get("source") in ("win32_caret", "uia_focused"), (
            f"expected top-level source in caret_ready response: {caret_out}"
        )
        assert caret_out.get("source") == caret_out["caret"]["source"]
        print(
            f"[PASS] wait(caret_ready): {caret_ms:.2f} ms "
            f"(source={caret_out['source']})"
        )

        # 3c. Verify wait(kind='title_changed') returns immediately when current title differs
        tc_out, _, err = client.call_tool(
            "wait",
            {"kind": "title_changed", "match_text": "Previous Title That Differs", "timeout_ms": 1000},
        )
        assert not err and tc_out.get("ok") and tc_out.get("waited_ms") == 0, (
            f"wait(title_changed) failed: {tc_out}"
        )
        print(f"[PASS] wait(title_changed): immediate return (title={tc_out.get('title')!r})")

        # 3d. Verify wait(kind='any') races multiple conditions and returns matched_index
        t0 = time.perf_counter()
        any_out, _, err = client.call_tool(
            "wait",
            {
                "kind": "any",
                "any": [
                    {"kind": "window_opened", "window_title": "NoSuchWindowTitleXYZ999"},
                    {"kind": "title_changed", "match_text": "Previous Title That Differs"},
                ],
                "timeout_ms": 1500,
            },
        )
        any_ms = (time.perf_counter() - t0) * 1000
        assert (
            not err
            and any_out.get("ok")
            and any_out.get("matched_index") == 1
            and any_out.get("matched_kind") == "title_changed"
        ), f"wait(any) failed: {any_out}"
        print(
            f"[PASS] wait(any): {any_ms:.2f} ms "
            f"(matched_index={any_out['matched_index']}, matched_kind={any_out['matched_kind']})"
        )

        # 4. Single-turn QuickJS-NG `run_script` mutating UIA controls in a loop
        t0 = time.perf_counter()
        script_code = """
            const controls = uia.query({ title_match: "WinAgent E2E Harness" });
            const btn = controls.find(c => c.role === "button" && c.name.startsWith("Submit"));
            const edit = controls.find(c => c.role === "edit");
            uia.focus(edit.ref_id);
            const caret = wait.caretReady(1500);
            const tc = wait.titleChanged("Different Previous Title", 1000);
            const raced = wait.any([
                { kind: "window_opened", window_title: "NoSuchWindowTitleXYZ999" },
                { kind: "title_changed", match_text: "Different Previous Title" }
            ], 1000);
            clipboard.setText("alias-check");
            const clipCheck = clipboard.getText();
            for (let i = 0; i < 3; i++) {
                uia.invoke(btn.ref_id);
            }
            uia.setValue(edit.ref_id, "Updated via QuickJS REPL");
            const active = win.active();
            const px = screen.pixel(active.rect.left + 40, active.rect.top + 40);
            const st = screen.sampleRect([
                active.rect.left + 20,
                active.rect.top + 20,
                active.rect.left + 200,
                active.rect.top + 120
            ]);
            const ocrRes = screen.ocr();
            const foundSubmit = screen.findText("Submit");
            const recipes = recipe.list();
            const refreshed = uia.query({ title_match: "WinAgent E2E Harness" });
            return {
                caretSource: caret.caret.source,
                titleChangedOk: Boolean(tc && tc.ok),
                waitAnyIdx: raced && raced.matched_index,
                ocrLines: ocrRes && ocrRes.line_count,
                ocrFoundSubmit: Boolean(foundSubmit && foundSubmit.found),
                recipeCount: Array.isArray(recipes) ? recipes.length : 0,
                clipCheck,
                pxHex: px.hex,
                sampleWidth: st.width,
                btnName: refreshed.find(c => c.role === "button" && c.name.startsWith("Submit")).name,
                editVal: refreshed.find(c => c.role === "edit").value
            };
        """
        repl_out, repl_imgs, err = client.call_tool(
            "run_script",
            {
                "session_id": "e2e",
                "reset": True,
                "code": script_code,
                "return_capture": "active_window",
            },
        )
        repl_ms = (time.perf_counter() - t0) * 1000
        assert not err and len(repl_imgs) == 1, f"run_script failed: {repl_out}"
        assert repl_out["result"]["btnName"] == "Submit (4)", f"Unexpected btnName: {repl_out}"
        assert repl_out["result"]["editVal"] == "Updated via QuickJS REPL", f"Unexpected editVal: {repl_out}"
        assert repl_out["result"]["titleChangedOk"] is True, f"titleChanged failed: {repl_out}"
        assert repl_out["result"]["waitAnyIdx"] == 1, f"wait.any failed: {repl_out}"
        assert repl_out["result"]["ocrLines"] >= 1, f"screen.ocr failed: {repl_out}"
        assert repl_out["result"]["ocrFoundSubmit"] is True, f"screen.findText('Submit') failed: {repl_out}"
        assert repl_out["result"]["recipeCount"] >= 3, f"recipe.list failed: {repl_out}"
        assert repl_out["result"]["clipCheck"] == "alias-check", f"clipboard alias failed: {repl_out}"
        assert repl_out["result"]["pxHex"].startswith("#"), f"Unexpected pxHex: {repl_out}"
        assert repl_out["result"]["sampleWidth"] == 180, f"Unexpected sampleWidth: {repl_out}"
        print(
            f"[PASS] Single-turn QuickJS-NG `run_script` (caretReady + wait.any + ocr + findText + recipe.list + 5 UIA ops + pixel/sampleRect + capture): "
            f"{repl_ms:.2f} ms (result={repl_out['result']})"
        )

        # 5. Sensitive-window denylist enforcement & full-desktop pixel redaction test
        denied_proc = subprocess.Popen(
            [sys.executable, "-c", WIN32_GUI_HELPER, "Proton Pass Mock Vault"],
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        client.call_tool(
            "wait",
            {"kind": "window_opened", "window_title": "Proton Pass Mock Vault", "timeout_ms": 4000},
        )

        denied_focus, _, focus_is_err = client.call_tool(
            "window",
            {"action": "focus", "title_match": "Proton Pass Mock Vault"},
        )
        assert focus_is_err and denied_focus["error"]["code"] == "DENIED_SENSITIVE_WINDOW", (
            f"Expected DENIED_SENSITIVE_WINDOW on focus, got: {denied_focus}"
        )

        denied_cap, _, cap_is_err = client.call_tool(
            "observe",
            {"scope": "window", "title_match": "Proton Pass Mock Vault", "vision": True},
        )
        assert cap_is_err and denied_cap["error"]["code"] == "DENIED_SENSITIVE_WINDOW", (
            f"Expected DENIED_SENSITIVE_WINDOW on direct window capture, got: {denied_cap}"
        )

        full_obs, full_imgs, full_err = client.call_tool(
            "observe",
            {"scope": "full", "vision": True, "uia": False, "windows": False},
        )
        assert not full_err and len(full_imgs) == 1
        assert full_obs.get("redacted_windows", 0) >= 1, f"Expected redacted_windows >= 1, got: {full_obs}"
        print(
            f"[PASS] Sensitive-window denylist & pixel redaction: DENIED_SENSITIVE_WINDOW enforced, "
            f"full-desktop capture redacted {full_obs['redacted_windows']} sensitive window(s)"
        )

        # Verify WinAgent's own overlay HWNDs never leak into window(action='list')
        win_list, _, list_err = client.call_tool("window", {"action": "list"})
        assert not list_err and win_list["ok"]
        leaked = [w for w in win_list["windows"] if w.get("title", "").startswith("RustUse ")]
        assert not leaked, f"Overlay window leaked into window list: {leaked}"

        # Close clean harness window via WinAgent
        close_out, _, close_err = client.call_tool(
            "window",
            {"action": "close", "title_match": "WinAgent E2E Harness"},
        )
        assert not close_err and close_out["ok"]

        conhost_after = count_conhost_windows()
        assert conhost_after <= conhost_before, f"conhost popup detected ({conhost_before} -> {conhost_after})"
        print(f"[PASS] Zero conhost.exe popup windows ({conhost_before} -> {conhost_after})")
        return 0
    finally:
        for p in (gui_proc, denied_proc, daemon_proc):
            if p is not None and p.poll() is None:
                p.kill()
        client.close()


if __name__ == "__main__":
    sys.exit(main())
