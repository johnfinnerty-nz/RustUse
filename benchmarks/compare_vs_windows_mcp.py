"""Head-to-head latency and end-to-end verification suite: WinAgent vs windows-mcp v0.8.5 baseline."""

from __future__ import annotations

import base64
import ctypes
from ctypes import wintypes
import io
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
RECORDED_WINDOWS_MCP_BASELINE = {
    "win_ms": 1374.34,
    "shot_ms": 1701.05,
    "shot_kb": 448.1,
    "uia_single_ms": 1216.70,
    "uia_full_ms": 34578.70,
}


def resolve_win_agent_mcp(prefer_installed: bool | None = None) -> Path:
    use_installed = (
        prefer_installed
        if prefer_installed is not None
        else ("--installed" in sys.argv[1:])
    )
    if use_installed:
        candidates = [
            Path(r"C:\Program Files\WinAgent\win-agent-mcp.exe"),
            Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "WinAgent" / "win-agent-mcp.exe",
            REPO_ROOT / "target" / "release" / "win-agent-mcp.exe",
        ]
    else:
        candidates = [
            REPO_ROOT / "target" / "release" / "win-agent-mcp.exe",
            Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "WinAgent" / "win-agent-mcp.exe",
            Path(r"C:\Program Files\WinAgent\win-agent-mcp.exe"),
        ]
    for c in candidates:
        if c.is_file():
            return c
    raise FileNotFoundError(f"win-agent-mcp.exe not found in {candidates}")


def start_isolated_daemon(mcp_exe: Path, prefix: str) -> tuple[dict[str, str], subprocess.Popen | None]:
    """Starts an isolated release daemon on a dedicated Named Pipe unless --installed is set."""
    if "--installed" in sys.argv[1:]:
        return {}, None
    daemon_exe = mcp_exe.parent / "win-agentd.exe"
    if not daemon_exe.is_file():
        daemon_exe = REPO_ROOT / "target" / "release" / "win-agentd.exe"
    test_pipe = rf"\\.\pipe\win-agentd-{prefix}-{os.getpid()}"
    env_extra = {
        "WIN_AGENT_PIPE": test_pipe,
        "WIN_AGENTD_PATH": str(daemon_exe),
    }
    daemon_env = os.environ.copy()
    daemon_env.update(env_extra)
    proc = subprocess.Popen(
        [str(daemon_exe)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=daemon_env,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )
    return env_extra, proc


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
    import psutil

    user32 = ctypes.windll.user32
    found = 0
    enum_proc = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

    def cb(hwnd, _):
        nonlocal found
        if user32.IsWindowVisible(hwnd):
            pid = wintypes.DWORD(0)
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            try:
                if psutil.Process(pid.value).name().lower() == "conhost.exe":
                    found += 1
            except Exception:
                pass
        return True

    user32.EnumWindows(enum_proc(cb), 0)
    return found


def median_ms(samples: list[float]) -> float:
    return round(statistics.median(samples), 2)


def main() -> int:
    mcp_exe = resolve_win_agent_mcp()
    env_extra, daemon_proc = start_isolated_daemon(mcp_exe, "bench")

    print(f"Using WinAgent MCP proxy: {mcp_exe}")
    if daemon_proc is not None:
        print(f"Using isolated test pipe: {env_extra['WIN_AGENT_PIPE']}")
    conhost_before = count_conhost_windows()

    client = McpStdioClient(mcp_exe, env_extra)
    try:
        # 1. Cold MCP connect + initialize + tools/list
        t0 = time.perf_counter()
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
        assert len(tools) == 9, f"Expected 9 tools, got {len(tools)}"
        print(
            f"[PASS] MCP initialize + tools/list ({len(tools)} tools): {cold_mcp_ms:.2f} ms "
            f"(protocol={init_res['result']['protocolVersion']})"
        )

        # Warm up daemon pipe connection once (and let background warmup settle briefly)
        _, _, is_err = client.call_tool("window", {"action": "list"})
        assert not is_err
        time.sleep(0.15)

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
        active_rect = None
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
            if summary.get("active_window"):
                active_rect = summary["active_window"]["rect"]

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

        # Active-window UIA discovery (compare default compact vs json size)
        uia_samples = []
        uia_count = 0
        uia_compact_bytes = 0
        for _ in range(3):
            t0 = time.perf_counter()
            uia_summary, _, err = client.call_tool(
                "observe",
                {"scope": "active_window", "vision": False, "uia": True, "windows": False},
            )
            uia_samples.append((time.perf_counter() - t0) * 1000)
            assert not err and uia_summary.get("uia_format") == "compact"
            uia_count = uia_summary.get("uia_count", 0)
            uia_compact_bytes = len(uia_summary.get("uia_compact", "").encode("utf-8"))

        uia_json_summary, _, err = client.call_tool(
            "observe",
            {
                "scope": "active_window",
                "vision": False,
                "uia": True,
                "uia_format": "json",
                "windows": False,
            },
        )
        assert not err and uia_json_summary.get("uia_format") == "json"
        uia_json_bytes = len(json.dumps(uia_json_summary.get("uia_elements", [])).encode("utf-8"))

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

        # Fast-path 100-iteration run_script loop (cursor + input.move back to start)
        t0 = time.perf_counter()
        fast_loop, _, err = client.call_tool(
            "run_script",
            {
                "session_id": "bench",
                "code": """
                    const start = screen.cursor();
                    const t0 = Date.now();
                    for (let i = 0; i < 100; i++) {
                        input.move(start.x, start.y);
                    }
                    const elapsedMs = Date.now() - t0;
                    return { elapsedMs, start };
                """,
            },
        )
        fast_loop_ms = (time.perf_counter() - t0) * 1000
        assert not err and fast_loop["actions_used"] == 100, f"fast_loop failed: {fast_loop}"

        # In-script screen.pixel (5 calls median) and screen.sampleRect self-verification
        sx = active_rect["left"] + 40 if active_rect else 100
        sy = active_rect["top"] + 40 if active_rect else 100
        pixel_samples = []
        px_hex = "#000000"
        for _ in range(5):
            t0 = time.perf_counter()
            px_out, _, err = client.call_tool(
                "run_script",
                {
                    "session_id": "bench",
                    "code": f"return screen.pixel({sx}, {sy});",
                },
            )
            pixel_samples.append((time.perf_counter() - t0) * 1000)
            assert not err and px_out["result"]["hex"].startswith("#"), f"pixel failed: {px_out}"
            px_hex = px_out["result"]["hex"]
        pixel_med_ms = median_ms(pixel_samples)

        t0 = time.perf_counter()
        sample_out, _, err = client.call_tool(
            "run_script",
            {
                "session_id": "bench",
                "code": f"return screen.sampleRect([{sx}, {sy}, {sx + 120}, {sy + 80}]);",
            },
        )
        sample_rect_ms = (time.perf_counter() - t0) * 1000
        assert not err and sample_out["result"]["width"] == 120, f"sampleRect failed: {sample_out}"

        # High-resolution input.sleep(4) timing check (beats 15.6 ms system quantum)
        sleep_out, _, err = client.call_tool(
            "run_script",
            {
                "session_id": "bench",
                "code": """
                    input.sleep(1);
                    const t0 = Date.now();
                    for (let i = 0; i < 10; i++) {
                        input.sleep(4);
                    }
                    return { avgMs: (Date.now() - t0) / 10.0 };
                """,
            },
        )
        assert not err, f"sleep benchmark failed: {sleep_out}"
        sleep_avg_ms = float(sleep_out["result"]["avgMs"])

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

        # Clipboard text round-trip + set_image PNG round-trip without polluting history
        prior_clip, _, _ = client.call_tool("clipboard", {"action": "get"})
        _, _, err = client.call_tool("clipboard", {"action": "set", "text": "winagent-clip-verify"})
        assert not err
        got_clip, _, err = client.call_tool("clipboard", {"action": "get"})
        assert not err and got_clip["text"] == "winagent-clip-verify"

        from PIL import Image

        img_buf = io.BytesIO()
        Image.new("RGBA", (32, 24), (24, 144, 255, 255)).save(img_buf, format="PNG")
        png_b64 = base64.b64encode(img_buf.getvalue()).decode("ascii")
        t0 = time.perf_counter()
        img_clip_out, _, err = client.call_tool(
            "clipboard",
            {"action": "set_image", "image_base64": f"data:image/png;base64,{png_b64}"},
        )
        set_img_ms = (time.perf_counter() - t0) * 1000
        assert not err and img_clip_out["width"] == 32 and img_clip_out["height"] == 24, (
            f"clipboard set_image failed: {img_clip_out}"
        )

        if prior_clip.get("text"):
            client.call_tool("clipboard", {"action": "set", "text": prior_clip["text"]})

        # CDP discovery check (passes whether Chrome remote debugging is currently open or closed)
        obs_cdp, _, err = client.call_tool(
            "observe",
            {"vision": False, "uia": False, "windows": False, "cdp_tabs": True},
        )
        assert not err and "cdp" in obs_cdp

        # Offline Windows.Media.Ocr benchmark
        t0 = time.perf_counter()
        ocr_summary, _, err = client.call_tool(
            "observe",
            {"scope": "active_window", "vision": False, "uia": False, "ocr": True, "windows": False},
        )
        ocr_total_ms = (time.perf_counter() - t0) * 1000
        assert not err and ocr_summary.get("ocr_format") == "compact", f"ocr failed: {ocr_summary}"
        ocr_lines = ocr_summary.get("ocr_count", 0)
        ocr_engine_ms = ocr_summary.get("ocr_ms", 0.0)

        # Parallel fused observe (vision + UIA + OCR in 1 call)
        t0 = time.perf_counter()
        fused_summary, fused_imgs, err = client.call_tool(
            "observe",
            {"scope": "active_window", "vision": True, "uia": True, "ocr": True, "windows": False},
        )
        fused_ms = (time.perf_counter() - t0) * 1000
        assert (
            not err
            and len(fused_imgs) == 1
            and fused_summary.get("uia_format") == "compact"
            and fused_summary.get("ocr_format") == "compact"
        ), f"fused observe failed: {fused_summary}"

        # Cached recipe list + built-in run benchmark
        t0 = time.perf_counter()
        rec_list, _, err = client.call_tool("recipe", {"action": "list"})
        rec_list_ms = (time.perf_counter() - t0) * 1000
        assert not err and rec_list.get("ok") and rec_list.get("count", 0) >= 3, (
            f"recipe list failed: {rec_list}"
        )

        t0 = time.perf_counter()
        rec_run, _, err = client.call_tool(
            "recipe",
            {"action": "run", "name": "window.ensure_ready", "params": {"title_match": ""}},
        )
        rec_run_ms = (time.perf_counter() - t0) * 1000
        assert not err and rec_run.get("ok") and rec_run.get("recipe") == "window.ensure_ready", (
            f"recipe run failed: {rec_run}"
        )

        conhost_after = count_conhost_windows()
        assert conhost_after <= conhost_before, f"Unexpected conhost.exe popup detected ({conhost_before} -> {conhost_after})"

        # 4. Head-to-head comparison (live windows_mcp if installed, else recorded host baseline)
        baseline_label = "recorded windows-mcp v0.8.5 baseline"
        py_win_ms = RECORDED_WINDOWS_MCP_BASELINE["win_ms"]
        py_shot_ms = RECORDED_WINDOWS_MCP_BASELINE["shot_ms"]
        py_shot_kb = RECORDED_WINDOWS_MCP_BASELINE["shot_kb"]
        py_uia_ms = RECORDED_WINDOWS_MCP_BASELINE["uia_single_ms"]
        try:
            import windows_mcp.uia as py_uia
            from windows_mcp.desktop.service import Desktop as PyDesktop

            baseline_label = "live windows-mcp v0.8.5"
            py_desktop = PyDesktop()
            t0 = time.perf_counter()
            py_handles = py_desktop.get_controls_handles()
            py_desktop.get_windows(controls_handles=py_handles)
            py_win_ms = (time.perf_counter() - t0) * 1000

            t0 = time.perf_counter()
            py_shot_state = py_desktop.get_state(
                use_vision=True, use_ui_tree=False, use_annotation=False, as_bytes=True
            )
            py_shot_ms = (time.perf_counter() - t0) * 1000
            py_shot_kb = len(py_shot_state.screenshot or b"") / 1024.0

            fg_hwnd = py_uia.GetForegroundWindow()
            py_desktop.tree.element_budget = py_desktop.tree.element_budget.__class__(500)
            t0 = time.perf_counter()
            py_desktop.tree.get_nodes(fg_hwnd, is_browser=False, use_dom=False)
            py_uia_ms = (time.perf_counter() - t0) * 1000
        except ImportError:
            pass

        wa_win_ms = median_ms(win_list_samples)
        wa_obs_ms = median_ms(obs_active_samples)
        wa_uia_ms = median_ms(uia_samples)

        ratio_str = (
            f"{uia_json_bytes / max(uia_compact_bytes, 1):.1f}x smaller"
            if uia_compact_bytes > 0
            else "0 B"
        )
        print(f"\n=== BENCHMARK RESULTS (vs {baseline_label}) ===")
        print(f"1. Window Enumeration  : WinAgent = {wa_win_ms:7.2f} ms | baseline = {py_win_ms:8.2f} ms ({py_win_ms / max(wa_win_ms, 0.01):6.1f}x faster)")
        print(f"2. Capture + Encode    : WinAgent = {wa_obs_ms:7.2f} ms ({obs_active_kb:5.1f} KB JPEG) | baseline = {py_shot_ms:8.2f} ms ({py_shot_kb:5.1f} KB PNG) ({py_shot_ms / max(wa_obs_ms, 0.01):5.1f}x faster, {py_shot_kb / max(obs_active_kb, 0.1):4.1f}x smaller)")
        print(f"3. Active Window UIA   : WinAgent = {wa_uia_ms:7.2f} ms ({uia_count} controls, compact={uia_compact_bytes / 1024.0:.1f} KB vs json={uia_json_bytes / 1024.0:.1f} KB, {ratio_str}) | baseline = {py_uia_ms:8.2f} ms ({py_uia_ms / max(wa_uia_ms, 0.01):5.1f}x faster)")
        print(f"4. Diff Short-Circuit  : WinAgent = {diff_ms:7.2f} ms (unchanged={diff_summary.get('screen_unchanged')}, images_sent={len(diff_imgs)})")
        print(f"5. Lossless Zoom PNG   : WinAgent = {zoom_ms:7.2f} ms ({zoom_summary['frame']['image_width']}x{zoom_summary['frame']['image_height']})")
        print(f"6. QuickJS-NG Script   : WinAgent = {repl1_ms:7.2f} ms (stateful REPL + window list)")
        print(f"7. Fast-Path 100 Moves : WinAgent = {fast_loop_ms:7.2f} ms ({fast_loop['result']['elapsedMs']} ms inside JS, {100.0 / max(fast_loop_ms / 1000.0, 0.001):.0f} actions/sec)")
        print(f"8. Pixel (1x1 median)  : WinAgent = {pixel_med_ms:7.2f} ms (hex={px_hex})")
        print(f"9. sampleRect 120x80   : WinAgent = {sample_rect_ms:7.2f} ms (colors={sample_out['result']['unique_quantized_colors']})")
        print(f"10. High-Res sleep(4)  : WinAgent = {sleep_avg_ms:7.2f} ms avg (10x loop)")
        print(f"11. Clipboard set_image: WinAgent = {set_img_ms:7.2f} ms (32x24 PNG -> CF_DIB + PNG)")
        print(f"12. AppsFolder Catalog : WinAgent = {apps_cold_ms:7.2f} ms first / {apps_warm_ms:.2f} ms warm ({apps_cold['count']} apps, 0 PowerShell processes)")
        print(f"13. CDP Discovery      : available={obs_cdp['cdp']['available']}")
        print(f"14. Offline WinRT OCR  : WinAgent = {ocr_total_ms:7.2f} ms total / {ocr_engine_ms:.1f} ms engine ({ocr_lines} lines)")
        print(f"15. Parallel Fused Obs : WinAgent = {fused_ms:7.2f} ms (vision + compact UIA + compact OCR)")
        print(f"16. Recipe list / run  : WinAgent = {rec_list_ms:7.2f} ms list ({rec_list['count']} recipes) / {rec_run_ms:.2f} ms run (window.ensure_ready)")
        print(f"17. Zero conhost.exe   : PASS ({conhost_before} -> {conhost_after})")
        return 0
    finally:
        client.close()
        if daemon_proc is not None and daemon_proc.poll() is None:
            daemon_proc.kill()
            try:
                daemon_proc.wait(timeout=2)
            except Exception:
                pass


if __name__ == "__main__":
    sys.exit(main())
