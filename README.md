# Claude Usage

English | [简体中文](README.zh-CN.md)

See how many tokens Claude Code and Codex used, by model, and what that would cost at API list prices. A tiny native Linux window that reads local session logs and makes no network requests.

![The five charts morphing into each other](docs/morph.webp)

(Images use synthetic data.)

## What it does

- **Five charts**: bars, river, calendar, clock, and a flow from model to token type. Switching charts sends 20,000 particles from the old shape to the new one.
- **Claude Code and Codex**: together or one at a time. The switch appears once both have usage.
- **Drill down**: click a bar or a day to open it. Right click or `Esc` goes back, `1`–`5` switch charts.
- **Prices**: input, output, cache write and cache read for each model, with the list price per million tokens.
- **Keeps history**: usage stays after the tools delete old logs, and long ranges group by week, month, quarter and year.
- **English and Chinese**: follows the system language. The button in the title bar switches it.

![The window](docs/window.webp)

## Performance

A 16-core Linux PC, a window of about 1000×800, measured on a virtual display with Claude Code logs:

| | |
|---|---|
| Launch to numbers on screen | about 120 ms |
| One animation frame (20,000 particles, one thread, no GPU) | about 0.7 ms |
| Checking for new usage (5,400 files, 15 GB) | about 3 ms |
| First read of 15 GB | about 6 s |
| Idle window | no CPU use, no timer wakeups |
| Private memory | 24–30 MB |

Static parts are drawn once, and each frame repaints only what moved. Particles are written straight to pixels, with AVX2 when available and a portable path otherwise. There are no third-party Rust dependencies.

## Install

You need Linux and the GTK 3 runtime, which most desktops already have. Tested on Ubuntu 26.04.

**Prebuilt (x86-64)**: download the archive from [Releases](https://github.com/YOLOW92/claude-usage/releases), unpack it and run `./install.sh`. It needs glibc 2.35 or newer (Ubuntu 22.04 and later); on older systems, build from source.

**From source**: you need Rust, but no `-dev` packages.

```sh
git clone https://github.com/YOLOW92/claude-usage
cd claude-usage
./install.sh
```

It installs to `~/.local` without sudo. Look for "Claude Usage" in your app list, or use the terminal:

```sh
claude-usage --text
```

## How it counts

- **Claude Code**: `~/.claude/projects`, or `$CLAUDE_CONFIG_DIR/projects`. Covers the CLI and the desktop app's Code tab, not claude.ai chats, cloud sessions, Cowork or other computers.
- **Codex**: `sessions` and `archived_sessions` in `~/.codex`, or `$CODEX_HOME`, including compressed `.jsonl.zst` files. Written from the format in the Codex source code and tested with generated logs, not yet with real ones. Please [open an issue](https://github.com/YOLOW92/claude-usage/issues) if a number looks wrong.
- Each response counts once, even when a session was forked or copied. Days follow your local time zone.
- Costs are estimates at API list prices. Subscriptions are not billed this way. The price table is in [`src/price.rs`](src/price.rs); a model without a list price is estimated from its family and marked ≈.

## Your data

`~/.local/share/claude-usage` holds totals, file positions and IDs for removing duplicates, never conversation text. Hourly data older than 90 days is merged into days. Open the app at least once before the tools delete old logs, or that usage is lost.

For development, set `CLAUDE_USAGE_DATA` to a scratch folder so your own history stays untouched. `--png` and `--bench` render and time frames without a window; see the end of [`src/ui.rs`](src/ui.rs).

## License

[MIT](LICENSE). A personal project, not affiliated with Anthropic or OpenAI. Claude and Codex are trademarks of their owners.
