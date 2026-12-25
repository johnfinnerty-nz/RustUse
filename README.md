# WinAgent

High-speed native Windows 11 computer-use daemon (`win-agentd.exe`) and thin MCP stdio proxy (`win-agent-mcp.exe`) built in Rust (`windows-rs` + `QuickJS-NG`).

## Key Capabilities

- **Persistent native daemon (`win-agentd.exe`)** communicating over a user-SID-scoped Windows Named Pipe (`\\.\pipe\win-agentd-<SID>`) with an explicit current-user DACL and Medium mandatory integrity SACL (`S:(ML;;NW;;;ME)`).
- **7-tool flat MCP surface (`win-agent-mcp.exe`)**: `observe`, `act`, `run_script`, `wait`, `window`, `app`, and `clipboard`.
- **Hybrid-GPU-safe capture (`Windows.Graphics.Capture` + GDI fallback)**: `Direct3D11CaptureFramePool` (`IsBorderRequired = false`) with automatic idle session release, mutation-aware post-action frame freshness, `D3D11_BOX` `CopySubresourceRegion` sub-region readback for fast `screen.pixel` / `screen.sampleRect`, `xxh3` 64x64 tile diffing, frame-quiescence settle detection, zero-swizzle `BGRA` AVX2 resizing (`fast_image_resize`), SIMD JPEG encoding (`jpeg-encoder`), lossless PNG `zoom_rect` crops, and server-side `frame_id` coordinate mapping.
- **Single-IPC UI Automation (`IUIAutomation6` on dedicated MTA worker)**: `FindAllBuildCache` active-window discovery with `ConnectionTimeout` and `TransactionTimeout` protection, compact tabular `uia_format: "compact"` default output (`uia_format: "json"` optional), and direct `ref_id` pattern execution (`Invoke`, `SetValue`, `Toggle`, `Select`, `ExpandCollapse`, `Scroll`).
- **Event-driven waits and high-resolution pacing**: `wait(kind="caret_ready")` / `wait.caretReady()` checks both Win32 `GetGUIThreadInfo` and UIA focused editable controls (covering WinUI 3 apps with software XAML carets), and input/sleep pacing uses thread-local `CreateWaitableTimerExW` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) for ~1 ms accuracy without global timer changes.
- **In-process QuickJS-NG REPL (`run_script`)**: Persistent per-`session_id` JavaScript contexts with synchronous `screen`, `uia`, `input`, `win`, `app`, `wait`, `clipboard` (including `clipboard.setImage` / `clipboard.pasteImage`), and `cdp` bindings, strict 64 MB memory cap, action budget cap, deadline interrupt handler, and zero raw filesystem or shell access.
- **Fast-agent workflow**: For multi-turn GUI tasks inside long conversations, follow the `win-agent-computer-use` skill (delegate GUI execution to a fresh-context fast subagent, use compact UIA and in-script checks, and paste locally rendered PNGs for graphics).
- **Lightweight Chrome/Edge CDP bridge**: Connects to local `DevToolsActivePort` (`chrome://inspect/#remote-debugging`) or loopback `--remote-debugging-port` endpoints so mixed browser + desktop tasks execute in a single turn.
- **Google-style live HUD and separate highlighted cursor**: Displays a click-through, non-activating `"RustUse Invoked (Esc to cancel)"` stadium pill at the top of the primary monitor and a highlighted Google-Blue **`RustUse`** second cursor (restoring your physical cursor after click/drag/scroll mutations, and pulsing on UIA actions without moving your hardware mouse). Both windows use `WDA_EXCLUDEFROMCAPTURE` so screenshots and pixel checks stay clean, and physical `Esc` cancels immediately while active or lingering (`enable_overlay` and `enable_virtual_cursor` in `%APPDATA%\WinAgent\config.toml`).
- **Safety guardrails**:
  - Locally signed `uiAccess="true"` deployment under `C:\Program Files\WinAgent\` (automates elevated windows without granting Administrator filesystem or registry privileges).
  - Global `Ctrl+Alt+Pause` emergency abort hotkey that cancels running batches/scripts immediately and releases all modifier keys and mouse buttons.
  - Default sensitive-window denylist and full-screen pixel redaction for password managers (`%APPDATA%\WinAgent\config.toml`).

## Building & Testing

```powershell
cargo test --workspace
cargo build --release --workspace
cargo build --release --features uiaccess --target-dir target/release-uiaccess
```

## Installing Signed `uiAccess="true"` Mode (One-Time Elevated Step)

Run in an elevated PowerShell prompt:

```powershell
powershell.exe -ExecutionPolicy Bypass -File "C:\Users\johnf\User Data\WinAgent\scripts\install-uiaccess.ps1"
```

To uninstall:

```powershell
powershell.exe -ExecutionPolicy Bypass -File "C:\Users\johnf\User Data\WinAgent\scripts\uninstall-uiaccess.ps1"
```
