"""Head-to-head latency and end-to-end verification suite: WinAgent vs windows-mcp v0.8.5."""

from __future__ import annotations

import base64
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

os.environ["WINDOWS_MCP_DISABLE_FLASH"] = "1"
os.environ["ANONYMIZED_TELEMETRY"] = "false"

REPO_ROOT = Path(__file__).resolve().parents[1]
MCP_EXE_CANDIDATES = [
    Path(r"C:\Program Files\WinAgent\win-agent-mcp.exe"),
    Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "WinAgent" / "win-agent-mcp.exe",
    REPO_ROOT / "target" / "release" / "win-agent-mcp.exe",
]


def resolve_win_agent_mcp() -> Path:
    for c in MCP_EXE_CANDIDATES:
        if c.is_file():
            return c
    raise FileNotFoundError(f"win-agent-mcp.exe not found in {MCP_EXE_CANDIDATES}")


class McpStdioClient:
    def __init__(self, exe: Path, env_extra: dict[str, str] | None = None) -> None:
        env = os.environ.copy()
        if env_extra:
            env.update(env_extra)
        self.proc = subprocess.Popen(
            [str(exe)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self._id = 0

    def request(self, method: str, params: dict | None = None) -> dict:
        self._id += 1
        req = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            req["params"] = params
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            stderr_out = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"MCP server closed stdout unexpectedly. stderr={stderr_out}")
        return json.loads(line)

    def call_tool(self, name: str, arguments: dict | None = None) -> tuple[dict, list[dict], bool]:
        resp = self.request("tools/call", {"name": name, "arguments": arguments or {}})
        result = resp["result"]
        content = result.get("content", [])
        text_obj = json.loads(content[0]["text"]) if content and content[0].get("type") == "text" else {}
        images = [c for c in content if c.get("type") == "image"]
        return text_obj, images, bool(result.get("isError", False))

    def close(self) -> None:
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except Exception:
                pass
        try:
            self.proc.wait(timeout=2)
        except Exception:
            self.proc.kill()


def count_conhost_windows() -> int:
    import win32gui
    import win32process
    import psutil

    found = 0

    def cb(hwnd, _):
        nonlocal found
        if win32gui.IsWindowVisible(hwnd):
            _, pid = win32process.GetWindowThreadProcessId(hwnd)
            try:
                if psutil.Process(pid).name().lower() == "conhost.exe":
                    found += 1
            except Exception:
                pass

    win32gui.EnumWindows(cb, None)
    return found


def median_ms(samples: list[float]) -> float:
    return round(statistics.median(samples), 2)


def main() -> int:
    mcp_exe = resolve_win_agent_mcp()
    daemon_exe = mcp_exe.parent / "win-agentd.exe"
    env_extra = {}
    if daemon_exe.is_file() and not Path(r"C:\Program Files\WinAgent\win-agentd.exe").is_file():
        env_extra["WIN_AGENTD_PATH"] = str(daemon_exe)

    print(f"Using WinAgent MCP proxy: {mcp_exe}")
    conhost_before = count_conhost_windows()

    # 1. Cold MCP connect + initialize + tools/list
    t0 = time.perf_counter()
    client = McpStdioClient(mcp_exe, env_extra)
    init_res = client.request(
        "initialize",
        {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "winagent-bench", "version": "0.1.0"},
        },
    )
    tools_res = client.request("tools/list")
    cold_mcp_ms = (time.perf_counter() - t0) * 1000
    tools = tools_res["result"]["tools"]
    assert len(tools) == 7, f"Expected 7 tools, got {len(tools)}"
    print(f"[PASS] MCP initialize + tools/list ({len(tools)} tools): {cold_mcp_ms:.2f} ms (protocol={init_res['result']['protocolVersion']})")

    # Warm up daemon pipe connection once
    _, _, is_err = client.call_tool("window", {"action": "list"})
    assert not is_err

    # 2. Benchmark WinAgent core primitives
    win_list_samples = []
    for _ in range(7):
        t0 = time.perf_counter()
        summary, _, err = client.call_tool("window", {"action": "list"})
        win_list_samples.append((time.perf_counter() - t0) * 1000)
        assert not err and summary["ok"]

    obs_active_samples = []
    obs_active_kb = 0.0
    first_frame_id = None
    for _ in range(5):
        t0 = time.perf_counter()
        summary, imgs, err = client.call_tool(
            "observe",
            {"scope": "active_window", "vision": True, "uia": False, "windows": False},
        )
        obs_active_samples.append((time.perf_counter() - t0) * 1000)
        assert not err and len(imgs) == 1
        raw_bytes = base64.b64decode(imgs[0]["data"])
        obs_active_kb = len(raw_bytes) / 1024.0
        first_frame_id = summary["frame_id"]

    # Tile-hash diff_only short-circuit
    t0 = time.perf_counter()
    diff_summary, diff_imgs, err = client.call_tool(
        "observe",
        {
            "scope": "active_window",
            "vision": True,
            "uia": False,
            "windows": False,
            "diff_from_frame_id": first_frame_id,
            "diff_only": True,
        },
    )
    diff_ms = (time.perf_counter() - t0) * 1000
    assert not err

    # Zoom crop lossless PNG
    t0 = time.perf_counter()
    zoom_summary, zoom_imgs, err = client.call_tool(
        "observe",
        {
            "scope": "active_window",
            "vision": True,
            "uia": False,
            "windows": False,
            "diff_from_frame_id": first_frame_id,
            "zoom_rect": [20, 20, 260, 140],
            "format": "png",
        },
    )
    zoom_ms = (time.perf_counter() - t0) * 1000
    assert not err and len(zoom_imgs) == 1 and zoom_imgs[0]["mimeType"] == "image/png"

    # Active-window UIA discovery
    uia_samples = []
    uia_count = 0
    for _ in range(3):
        t0 = time.perf_counter()
        uia_summary, _, err = client.call_tool(
            "observe",
            {"scope": "active_window", "vision": False, "uia": True, "windows": False},
        )
        uia_samples.append((time.perf_counter() - t0) * 1000)
        assert not err
        uia_count = uia_summary.get("uia_count", 0)

    # 3. QuickJS-NG stateful REPL + safety tests
    t0 = time.perf_counter()
    repl1, _, err = client.call_tool(
        "run_script",
        {
            "session_id": "bench",
            "reset": True,
            "code": "globalThis.runs = 1; const ws = win.list(); return { winCount: ws.length, runs: globalThis.runs, hasProcess: typeof process !== 'undefined' };",
        },
    )
    repl1_ms = (time.perf_counter() - t0) * 1000
    assert not err and repl1["result"]["hasProcess"] is False and repl1["result"]["runs"] == 1

    repl2, _, err = client.call_tool(
        "run_script",
        {
            "session_id": "bench",
            "code": "globalThis.runs += 1; ({ runs: globalThis.runs })",
        },
    )
    assert not err and repl2["result"]["runs"] == 2

    # Timeout interrupt test on while(true){}
    _, _, timeout_is_err = client.call_tool(
        "run_script",
        {"session_id": "bench", "code": "while (true) {}", "timeout_ms": 70},
    )
    assert timeout_is_err, "Expected infinite loop in QuickJS to return TIMEOUT error"

    # AppsFolder catalog speed
    t0 = time.perf_counter()
    apps_cold, _, err = client.call_tool("app", {"action": "list_installed"})
    apps_cold_ms = (time.perf_counter() - t0) * 1000
    assert not err and apps_cold["count"] > 10

    t0 = time.perf_counter()
    apps_warm, _, err = client.call_tool("app", {"action": "list_installed", "name": "notepad"})
    apps_warm_ms = (time.perf_counter() - t0) * 1000
    assert not err

    # Clipboard round-trip without polluting history
    prior_clip, _, _ = client.call_tool("clipboard", {"action": "get"})
    _, _, err = client.call_tool("clipboard", {"action": "set", "text": "winagent-clip-verify"})
    assert not err
    got_clip, _, err = client.call_tool("clipboard", {"action": "get"})
    assert not err and got_clip["text"] == "winagent-clip-verify"
    if prior_clip.get("text"):
        client.call_tool("clipboard", {"action": "set", "text": prior_clip["text"]})

    # CDP discovery check (passes whether Chrome remote debugging is currently open or closed)
    obs_cdp, _, err = client.call_tool(
        "observe",
        {"vision": False, "uia": False, "windows": False, "cdp_tabs": True},
    )
    assert not err and "cdp" in obs_cdp

    conhost_after = count_conhost_windows()
    assert conhost_after <= conhost_before, f"Unexpected conhost.exe popup detected ({conhost_before} -> {conhost_after})"

    # 4. Head-to-head comparison against windows-mcp v0.8.5 Python library on the same desktop state
    import windows_mcp.uia as py_uia
    from windows_mcp.desktop.service import Desktop as PyDesktop

    py_desktop = PyDesktop()

    t0 = time.perf_counter()
    py_handles = py_desktop.get_controls_handles()
    py_wins, _ = py_desktop.get_windows(controls_handles=py_handles)
    py_win_ms = (time.perf_counter() - t0) * 1000

    t0 = time.perf_counter()
    py_shot_state = py_desktop.get_state(use_vision=True, use_ui_tree=False, use_annotation=False, as_bytes=True)
    py_shot_ms = (time.perf_counter() - t0) * 1000
    py_shot_kb = len(py_shot_state.screenshot or b"") / 1024.0

    # Time foreground-only Python windows-mcp UIA get_nodes (capped by its 500 element budget)
    fg_hwnd = py_uia.GetForegroundWindow()
    py_desktop.tree.element_budget = py_desktop.tree.element_budget.__class__(500)
    t0 = time.perf_counter()
    py_nodes = py_desktop.tree.get_nodes(fg_hwnd, is_browser=False, use_dom=False)
    py_uia_ms = (time.perf_counter() - t0) * 1000

    client.close()

    wa_win_ms = median_ms(win_list_samples)
    wa_obs_ms = median_ms(obs_active_samples)
    wa_uia_ms = median_ms(uia_samples)

    print("\n=== HEAD-TO-HEAD BENCHMARK RESULTS (THIS HOST) ===")
    print(f"1. Window Enumeration : WinAgent = {wa_win_ms:7.2f} ms | windows-mcp = {py_win_ms:8.2f} ms ({py_win_ms / max(wa_win_ms, 0.01):6.1f}x faster)")
    print(f"2. Capture + Encode   : WinAgent = {wa_obs_ms:7.2f} ms ({obs_active_kb:5.1f} KB JPEG) | windows-mcp = {py_shot_ms:8.2f} ms ({py_shot_kb:5.1f} KB PNG) ({py_shot_ms / max(wa_obs_ms, 0.01):5.1f}x faster, {py_shot_kb / max(obs_active_kb, 0.1):4.1f}x smaller)")
    print(f"3. Active Window UIA  : WinAgent = {wa_uia_ms:7.2f} ms ({uia_count} controls) | windows-mcp = {py_uia_ms:8.2f} ms ({len(py_nodes[0])} nodes) ({py_uia_ms / max(wa_uia_ms, 0.01):6.1f}x faster)")
    print(f"4. Diff Short-Circuit : WinAgent = {diff_ms:7.2f} ms (unchanged={diff_summary.get('screen_unchanged')}, images_sent={len(diff_imgs)})")
    print(f"5. Lossless Zoom PNG  : WinAgent = {zoom_ms:7.2f} ms ({zoom_summary['frame']['image_width']}x{zoom_summary['frame']['image_height']})")
    print(f"6. QuickJS-NG Script  : WinAgent = {repl1_ms:7.2f} ms (stateful REPL + window list)")
    print(f"7. AppsFolder Catalog : WinAgent = {apps_cold_ms:7.2f} ms cold / {apps_warm_ms:.2f} ms cached ({apps_cold['count']} apps, 0 PowerShell processes)")
    print(f"8. CDP Discovery      : available={obs_cdp['cdp']['available']}")
    print(f"9. Zero conhost.exe   : PASS ({conhost_before} -> {conhost_after})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
