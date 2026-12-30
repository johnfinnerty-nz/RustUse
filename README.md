# RustUse

High-speed native Windows 11 computer-use daemon (`win-agentd.exe`) and thin MCP stdio proxy (`win-agent-mcp.exe`) built in Rust (`windows-rs` + `QuickJS-NG`).

Created by John Finnerty (MIT License). Project notes and architecture diagram: [finnerty.me/projects/rustuse.html](https://finnerty.me/projects/rustuse.html).

RustUse is a development prototype. The [Windows x64 release](https://github.com/johnfinnerty-nz/RustUse/releases/tag/v0.1.1) includes an unsigned build and a SHA-256 checksum for the ZIP.

If you already have v0.1.0, you have the same three executables. [Version 0.1.1](https://github.com/johnfinnerty-nz/RustUse/compare/v0.1.0...v0.1.1) updated the citation metadata for the [Zenodo archive](https://doi.org/10.5281/zenodo.25650824). The ZIP checksums differ because the citation and its checksum changed.

## Naming Note

The project is branded **RustUse**. The crate and executable names (`win-agentd.exe`, `win-agent-mcp.exe`, `win-agent-launcher.exe` and `win-agent-proto`) stay unchanged for drop-in compatibility with existing local `uiAccess="true"` installations and MCP configurations.

## Key Capabilities

- **Persistent native daemon (`win-agentd.exe`)** communicating over a user-SID-scoped Windows Named Pipe (`\\.\pipe\win-agentd-<SID>`) with an explicit current-user DACL and Medium mandatory integrity SACL (`S:(ML;;NW;;;ME)`).
- **9-tool flat MCP surface (`win-agent-mcp.exe`)**: `observe`, `act`, `run_script`, `wait`, `window`, `app`, `clipboard`, `recipe` and `act_goal`.
- **Parallel fused `observe`**: Optionally focuses `focus_title` first, grabs raw BGRA once, redacts sensitive-window rects before OCR and runs JPEG/PNG encode, offline `Windows.Media.Ocr` and UIA discovery concurrently via `std::thread::scope`.
- **Offline `Windows.Media.Ocr` engine**: Dedicated MTA worker (`ocr.rs`) with compact `ocr_compact` output, virtual-desktop word bounding boxes, `screen.ocr()` / `screen.findText()` / `screen.clickText()` in QuickJS and `wait(kind="ocr_text")`.
- **Hybrid-GPU-safe capture (`Windows.Graphics.Capture` + GDI fallback)**: `Direct3D11CaptureFramePool` (`IsBorderRequired = false`) with automatic idle session release, mutation-aware post-action frame freshness, `D3D11_BOX` `CopySubresourceRegion` sub-region readback for fast `screen.pixel` / `screen.sampleRect`, `xxh3` 64x64 tile diffing, frame-quiescence settle detection, zero-swizzle `BGRA` AVX2 resizing (`fast_image_resize`), SIMD JPEG encoding (`jpeg-encoder`), lossless PNG `zoom_rect` crops and server-side `frame_id` coordinate mapping.
- **Single-IPC UI Automation (`IUIAutomation6` on dedicated MTA worker)**: `FindAllBuildCache` active-window discovery with `ConnectionTimeout` and `TransactionTimeout` protection, compact tabular `uia_format: "compact"` default output (`uia_format: "json"` optional) and direct `ref_id` pattern execution (`Invoke`, `SetValue`, `Toggle`, `Select`, `ExpandCollapse`, `Scroll`).
- **Event-racing waits and high-resolution pacing**: `wait(kind="any")` / `wait.any([...])` races multiple conditions (`active_window`, `window_opened`, `title_changed`, `focus_changed`, `caret_ready`, `uia_match`, `ocr_text`, `screen_changed`) and returns `matched_index` and `matched_kind`. `wait(kind="caret_ready")` checks both Win32 `GetGUIThreadInfo` and UIA focused editable controls (covering WinUI 3 apps with software XAML carets), and input/sleep pacing uses thread-local `CreateWaitableTimerExW` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) for ~1 ms accuracy without global timer changes.
- **In-process QuickJS-NG REPL (`run_script`)**: Persistent per-`session_id` JavaScript contexts with synchronous `screen`, `uia`, `input`, `win`, `app`, `wait`, `clipboard` (including `clipboard.setImage` / `clipboard.pasteImage`), `recipe` and `cdp` bindings, strict 64 MB memory cap, action budget cap, deadline interrupt handler and zero raw filesystem or shell access.
- **Parameterized QuickJS recipe cache (`recipe`)**: Stores reusable scripts under `%APPDATA%\WinAgent\recipes\` (overridable via `WIN_AGENT_RECIPES_DIR`) alongside built-in recipes (`window.ensure_ready`, `vscode.new_file_and_save`, `paint.paste_image`) so recurring workflows run in a single MCP call.
- **Embedded native reflex micro-agent (`act_goal`)**: Uses a persistent WinHTTP/2 client (`reflex.rs`) to drive multi-step goals locally inside the daemon. Defaults to `gemini-3.5-flash-lite` via the Gemini `v1/interactions` API (`thinking_level: "minimal"`, `store: false`, `x-goog-api-key` from `GEMINI_API_KEY` or `reflex_api_key_file`). Also supports local OpenAI-compatible servers (such as Ollama) via `WIN_AGENT_REFLEX_ENDPOINT` or `reflex_endpoint` in `%APPDATA%\WinAgent\config.toml`.
- **Lightweight Chrome/Edge CDP bridge**: Connects to local `DevToolsActivePort` (`chrome://inspect/#remote-debugging`) or loopback `--remote-debugging-port` endpoints so mixed browser and desktop tasks execute in a single turn.
- **Live HUD and separate highlighted cursor**: Displays a click-through, non-activating `"RustUse Invoked (Esc to cancel)"` stadium pill at the top of the primary monitor and a highlighted **`RustUse`** second cursor (restoring your physical cursor after click/drag/scroll mutations and pulsing on UIA actions without moving your hardware mouse). Both windows use `WDA_EXCLUDEFROMCAPTURE` so screenshots and pixel checks stay clean, and physical `Esc` cancels immediately while active or lingering (`enable_overlay` and `enable_virtual_cursor` in `%APPDATA%\WinAgent\config.toml`).
- **Safety guardrails**:
  - Locally signed `uiAccess="true"` deployment under `C:\Program Files\WinAgent\` (automates elevated windows without granting Administrator filesystem or registry privileges).
  - Global `Ctrl+Alt+Pause` emergency abort hotkey that cancels running batches/scripts immediately and releases all modifier keys and mouse buttons.
  - Default sensitive-window denylist and full-screen pixel redaction for password managers (`%APPDATA%\WinAgent\config.toml`).

## Building and Testing

```powershell
cargo test --workspace
cargo build --release --workspace
cargo build --release --features uiaccess --target-dir target/release-uiaccess
```

## Installing Signed `uiAccess="true"` Mode (One-Time Elevated Step)

Run in an elevated PowerShell prompt from the repository root:

```powershell
powershell.exe -ExecutionPolicy Bypass -File ".\scripts\install-uiaccess.ps1"
```

To uninstall:

```powershell
powershell.exe -ExecutionPolicy Bypass -File ".\scripts\uninstall-uiaccess.ps1"
```

## Limitations

- Windows 11 x64 only.
- Prebuilt release binaries are unsigned development builds; SmartScreen warnings are expected.
- Elevated-window automation requires running the local `install-uiaccess.ps1` self-signing script in an elevated prompt.
