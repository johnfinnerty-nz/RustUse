"""End-to-end live Chromium CDP bridge test through WinAgent QuickJS-NG `run_script`."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

from compare_vs_windows_mcp import McpStdioClient, resolve_win_agent_mcp

BROWSER_CANDIDATES = [
    Path(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
    Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
]


def find_browser() -> Path:
    for p in BROWSER_CANDIDATES:
        if p.is_file():
            return p
    raise FileNotFoundError("Neither Chrome nor Edge found for headless CDP test")


def main() -> int:
    browser_exe = find_browser()
    tmp_profile = Path(tempfile.mkdtemp(prefix="winagent_cdp_test_"))
    html = (
        "<!doctype html><html><body>"
        "<h1 id='hdr'>Initial</h1>"
        "<input id='box' aria-label='Query Box' value=''/>"
        "<button id='go' onclick=\"document.getElementById('hdr').textContent = 'Done:' + document.getElementById('box').value\">Run</button>"
        "</body></html>"
    )
    data_url = "data:text/html," + urllib.parse.quote(html)

    mcp_exe = resolve_win_agent_mcp()
    daemon_exe = mcp_exe.parent / "win-agentd.exe"
    if not daemon_exe.is_file():
        daemon_exe = Path(__file__).resolve().parents[1] / "target" / "release" / "win-agentd.exe"

    test_pipe = rf"\\.\pipe\win-agentd-cdp-e2e-{os.getpid()}"
    env_extra = {
        "WIN_AGENT_PIPE": test_pipe,
        "WIN_AGENTD_PATH": str(daemon_exe),
        "WIN_AGENT_CDP_PORT": "19229",
    }

    daemon_env = os.environ.copy()
    daemon_env.update(env_extra)
    daemon_proc = subprocess.Popen(
        [str(daemon_exe)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=daemon_env,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )

    browser_proc = subprocess.Popen(
        [
            str(browser_exe),
            "--headless=new",
            "--remote-debugging-port=19229",
            f"--user-data-dir={tmp_profile}",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "about:blank",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )

    client = McpStdioClient(mcp_exe, env_extra)
    try:
        client.request(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "winagent-cdp-e2e", "version": "0.1.0"},
            },
        )

        # Wait up to 5s for headless browser port 9229 to open
        deadline = time.time() + 5.0
        while time.time() < deadline:
            obs, _, err = client.call_tool(
                "observe",
                {"vision": False, "uia": False, "windows": False, "cdp_tabs": True},
            )
            if not err and obs.get("cdp", {}).get("available") and len(obs["cdp"].get("tabs", [])) >= 1:
                break
            time.sleep(0.1)

        t0 = time.perf_counter()
        out, _, err = client.call_tool(
            "run_script",
            {
                "session_id": "cdp_e2e",
                "reset": True,
                "code": f"""
                    const tabs = cdp.tabs();
                    if (!tabs.length) throw new Error("no CDP tabs returned");
                    cdp.attach(tabs[0].id);
                    cdp.navigate({data_url!r});
                    cdp.waitSelector("#box", 3000);
                    cdp.fill("#box", "FastCDP");
                    cdp.click("#go");
                    const heading = cdp.eval("document.getElementById('hdr').textContent");
                    const ax = cdp.axTree();
                    return {{ tabCount: tabs.length, heading, axCount: ax.count }};
                """,
            },
        )
        elapsed_ms = (time.perf_counter() - t0) * 1000
        assert not err, f"CDP run_script failed: {out}"
        assert out["result"]["heading"] == "Done:FastCDP", f"Unexpected heading: {out}"
        assert out["result"]["axCount"] >= 2, f"Expected semantic AX nodes, got: {out}"
        print(
            f"[PASS] Single-turn QuickJS-NG + live Chromium CDP bridge (tabs + attach + navigate + waitSelector + fill + click + eval + axTree): "
            f"{elapsed_ms:.2f} ms (result={out['result']})"
        )
        return 0
    finally:
        client.close()
        for proc in (browser_proc, daemon_proc):
            if proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=2)
                except Exception:
                    pass
        shutil.rmtree(tmp_profile, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
