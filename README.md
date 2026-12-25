# Claude Usage

English | [简体中文](README.zh-CN.md)

See how many tokens Claude Code and Codex used, and what that would cost at API list prices. A black hole that floats on your Linux desktop and feeds on your sessions in real time, plus a full window for history. It reads local session logs and makes no network requests.

![Stars feed a black hole; finished ones are torn apart and swallowed](docs/float.webp)

## The floating black hole

- **The black hole is today.** It starts each day as a dot and grows with your usage, measured against your recent daily average. At midnight it collapses into a small star, and the last six days stay in a row below.
- **Each ring is a session**, as wide as its share of today's cost. The hue shows the model.
- **Each star is a running session** in orbit. A new one flies in from outside the picture, swings around the hole and is captured. Inner orbits are faster. A ribbon of gas connects it to the hole, and flares when a reply lands.
- **The line below** shows today's cost, today's tokens, and how fast that total grew over the last minute, cache included. Hover a star for its own output speed.
- **A dim star is waiting for you.** When a session finishes its reply, its ribbon drains away and the star dims. It lights up again when you answer.
- **Closed sessions are swallowed.** The star is stretched, torn into a stream and wound into the disk. This also happens after about 10 minutes of waiting.
- **Each planet is a running subagent**, circling the star of its session. When the subagent finishes, the planet spirals into that star, and the flash travels down the ribbon.
- **It has depth.** The camera slowly drifts up and down. Near stars are larger and brighter, far ones smaller, dimmer and cooler.
- **Light bends.** Stars that pass behind the hole stretch into arcs and rings. The lensing is computed from the Schwarzschild metric. It bends the drawn star field, not your real desktop.

Drag to move it, hover for details, double-click for the full window, right-click for size, lock and quit. The "Black hole" button in the full window shows or hides it. Clicks pass through the transparent parts.

It runs through X11 (XWayland on Wayland desktops), because native Wayland windows cannot place themselves or stay on top. Without X11, the full window opens instead. Subagents and running status come from Claude Code only.

## The full window

![The five charts morphing into each other](docs/morph.webp)

(Images use synthetic data.)

- **Five charts**: bars, river, calendar, clock, and a flow from model to token type. Switching charts sends 20,000 particles from the old shape to the new one.
- **Claude Code and Codex**: together or one at a time. The switch appears once both have usage.
- **Drill down**: click a bar or a day to open it. Right click or `Esc` goes back, `1`–`5` switch charts.
- **Prices**: input, output, cache write and cache read for each model, with the list price per million tokens.
- **Keeps history**: usage stays after the tools delete old logs, and long ranges group by week, month, quarter and year.
- **English and Chinese**: follows the system language. The button in the title bar switches it.

![The window](docs/window.webp)

## Performance

A 16-core Linux PC, with Claude Code logs. The full window was measured at about 1000×800 on a virtual display:

| | |
|---|---|
| Black hole, one frame (960×300, 2 sessions, one thread, no GPU) | about 1.5 ms |
| Same, large size (1296×405) with 8 sessions at once | about 4 ms, 14% of one core |
| Frame rate | up to 30 fps |
| Black hole when nothing runs, or all sessions wait | no CPU use, no wakeups |
| Full window, launch to numbers on screen | about 120 ms |
| One animation frame (20,000 particles, one thread, no GPU) | about 0.7 ms |
| Checking for new usage (5,400 files, 15 GB) | about 3 ms |
| First read of 15 GB | about 6 s |
| Idle window | no CPU use, no timer wakeups |
| Private memory, each window | 24–33 MB |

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

It installs to `~/.local` without sudo. Open "Claude Usage" from your app list to get the black hole. Open it again for the full window. It does not start at login. From a terminal:

```sh
claude-usage --float   # the black hole
claude-usage           # the full window
claude-usage --text    # a table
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
