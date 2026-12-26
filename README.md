# ctxline

`ctxline` is a tiny, zero-runtime-dependency Rust CLI status-line renderer for **Claude Code** and **Google Antigravity CLI (`agy`)**, built for **Windows 11**, **macOS**, and **Linux**. It reads the official status JSON payload piped to `stdin` and renders a fast, compact status line.

**Claude Code output:**

```text
deepseek-v4-pro[1m] │ ctx 38.2% │ 382K/1.0M │ ███████░░░░░░░░░░░
```

**Google Antigravity CLI (`agy`) output (auto-detected via `"product": "antigravity"`):**

```text
READY │ Gemini 4 Argon (Medium) │ ctx 14.2% │ 149.3K/1.0M │ ███░░░░░░░░░ │ main* │ plan · sandbox │ quota 94% (6d11h) │ tasks 1 · art 2 │ $0.42
```

## Privacy & Policy Compliance

`ctxline` is **100% passive and offline**:

- Reads **only** the official JSON payload piped to `stdin` by Claude Code or Google Antigravity CLI (plus optional local `transcript_path` fallback).
- Makes **zero network requests**, **never** reads OAuth tokens, credentials, browser cookies, or private/undocumented endpoints.
- Fully compliant with Google Antigravity and Anthropic Terms of Service — safe for daily use without any rate-limit or account risk.

## Requirements

- Rust `1.85+` (if building from source)
- Windows 11, macOS (Apple Silicon & Intel), or Linux

## Install

```sh
# from source
git clone https://github.com/gchigoo/ctxline.git
cd ctxline
cargo build --release
```

Prebuilt binaries are available from GitHub Releases:

| Platform | Artifact | Binary path |
| --- | --- | --- |
| Windows 11 (x64) | `ctxline-<version>-windows-x86_64.zip` | `C:\Path\To\ctxline.exe` |
| macOS Apple Silicon | `ctxline-<version>-macos-aarch64.tar.gz` | `/path/to/ctxline` |
| macOS Intel | `ctxline-<version>-macos-x86_64.tar.gz` | `/path/to/ctxline` |
| Linux (x64 static musl) | `ctxline-<version>-linux-x86_64.tar.gz` | `/path/to/ctxline` |
| Linux ARM64 (static musl) | `ctxline-<version>-linux-aarch64.tar.gz` | `/path/to/ctxline` |

### Checksum verification

Each release publishes per-asset `*.sha256` files and a combined `SHA256SUMS` manifest:

```sh
# macOS / Linux
shasum -a 256 -c ctxline-<version>-macos-aarch64.tar.gz.sha256
# or: sha256sum -c SHA256SUMS
```

```powershell
# Windows 11
Get-FileHash -Algorithm SHA256 ctxline-<version>-windows-x86_64.zip
```

### macOS install notes

- Browser-downloaded GitHub Release binaries carry a Gatekeeper quarantine attribute; remove it once after downloading:

  ```sh
  xattr -d com.apple.quarantine /path/to/ctxline
  ```

- You can place `ctxline` at `/usr/local/bin/ctxline` or `~/.local/bin/ctxline` (make sure `~/.local/bin` is on your `PATH`), and reference whichever path you chose in the configuration snippets below.
- When upgrading an already-running binary on macOS Apple Silicon, install to a temporary path and swap it atomically instead of overwriting in place:

  ```sh
  install -m 755 ctxline ~/.local/bin/ctxline.new && mv -f ~/.local/bin/ctxline.new ~/.local/bin/ctxline
  ```

## Google Antigravity CLI (`agy`) configuration

Antigravity CLI natively supports custom status-line commands via `/statusline` or `~/.gemini/antigravity-cli/settings.json`.

### Quick setup inside `agy`

- **macOS**: `/statusline /usr/local/bin/ctxline --color` (or `/statusline ~/.local/bin/ctxline --color`; add `--speed` to show `tok/s`)
- **Windows 11**: `/statusline C:\Tools\ctxline\ctxline.exe --color` (add `--speed` to show `tok/s`)

### Or edit `~/.gemini/antigravity-cli/settings.json`

#### macOS

Use `/usr/local/bin/ctxline` or replace it with `~/.local/bin/ctxline` if you installed there.

```json
{
  "statusLine": {
    "type": "command",
    "command": "/usr/local/bin/ctxline --color --layout single",
    "padding": 0
  }
}
```

#### Windows 11

```json
{
  "statusLine": {
    "type": "command",
    "command": "C:\\Tools\\ctxline\\ctxline.exe --color --layout single",
    "padding": 0
  }
}
```

Use `--layout two-line` for a two-line HUD (state/model/branch/mode on line 1, context meter/quota/tasks/cost on line 2), or `--compact` for context-only output. `ctxline` automatically adapts to `terminal_width` reported by `agy`.

## Claude Code configuration

Add a `statusLine` command in `~/.claude/settings.json`. Works seamlessly with both standard Claude Code accounts and custom API keys / third-party providers (`ANTHROPIC_BASE_URL`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`), because `ctxline` relies purely on the session payload piped to `stdin` rather than Anthropic OAuth usage APIs.

### macOS

Use `/usr/local/bin/ctxline` or replace it with `~/.local/bin/ctxline` if you installed there.

```json
{
  "statusLine": {
    "type": "command",
    "command": "/usr/local/bin/ctxline",
    "padding": 1
  }
}
```

### Windows 11

```json
{
  "statusLine": {
    "type": "command",
    "command": "C:\\Tools\\ctxline\\ctxline.exe",
    "padding": 1
  }
}
```

## Usage & Options

```text
ctxline [OPTIONS]

Options:
  -h, --help                 show usage and exit 0
  -V, --version              print `ctxline <version>` and exit 0
      --mode <MODE>          output mode: auto (default), compact, antigravity
      --compact              alias for `--mode compact`
      --antigravity          alias for `--mode antigravity`
      --layout <LAYOUT>      Antigravity layout: single (default), two-line
      --color[=<WHEN>]       ANSI colors: always or never (default: never; respects NO_COLOR)
      --no-color             disable ANSI colors
      --bar-width <N>        progress bar width in cells (4..=64, default: 18)
      --speed                show estimated output token throughput (tok/s) via local temp cache
      --speed-window <SECS>  enable speed with rolling window in seconds (5..=3600)
```

### Optional `--speed` throughput meter

- Disabled by default so `ctxline` performs **zero disk writes** unless you opt in.
- When enabled with `--speed`, stores a tiny per-user per-session sample file in the OS temp directory (`ctxline-speed-<uid>` on macOS/Linux, `ctxline-speed` on Windows, auto-pruned after 24h) — still **100% offline** with zero network calls or credential access.
- On **Antigravity CLI**, default `--speed` tracks active generation states (`working` / `thinking`) and excludes `idle`, `tool_use`, `reviewing`, and confirmation wait time.
- On **Claude Code** (or when `--speed-window <SECS>` is passed), computes rolling-window output throughput while trimming leading idle time before each burst.
- Because `ctxline` reads only `stdin` snapshots (not raw SSE streams), `--speed` measures effective output throughput (which may include TTFT / thinking time when the host updates `total_output_tokens` at turn end).
- Stale cache pruning is opportunistic: cleanup is triggered when new sessions initialize, and stale session state expires after 24h on load.

## Runtime behavior

1. When `context_window.used_percentage` is present, `ctxline` selects the token count (`current_usage` vs `total_input_tokens + total_output_tokens`) that aligns with the host's authoritative `used_percentage`, preventing multi-turn cumulative totals from disagreeing with live context occupancy; if no reported count aligns (for example after `/compact` or while `current_usage` is `null`), token display is derived from `used_percentage`.
2. When `used_percentage` is absent or `null`, `current_usage` (`input_tokens + cache_creation_input_tokens + cache_read_input_tokens`) is preferred over cumulative `total_*_tokens`; `null` fields never invalidate sibling native fields.
3. For Antigravity CLI multi-bucket `quota` payloads, `ctxline` prioritizes the enabled bucket matching the active model family before falling back to the lowest remaining enabled bucket.
4. If native fields are unavailable or invalid, streaming JSONL transcript estimation is used via `transcript_path` (regular files only, bounded read, zero-DOM allocation).
5. If both native and transcript paths fail, `ctxline` falls back safely to `0/<model-window>`.

Malformed input prints:

```text
ctxline │ no status json
```

## Model context windows

When `context_window.context_window_size` is missing (or `0` in Antigravity CLI), `ctxline` infers the window from `model.id` (falling back to `model.display_name`):

| Model match | Context window |
| --- | ---: |
| `deepseek-v4-pro[1m]` | 1,000,000 |
| `deepseek-v4-pro` | 1,000,000 |
| `deepseek-v4-flash` | 128,000 |
| `claude` + `1m` | 1,000,000 |
| `gemini` | 1,000,000 |
| unknown | 200,000 |

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
python scripts/smoke.py target/release/ctxline
```

On Windows 11, use `target\release\ctxline.exe` for the smoke script.

## License

MIT
