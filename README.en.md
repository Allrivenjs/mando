# mando — terminal dashboard and session manager for AI coding agents

[![CI](https://github.com/Allrivenjs/mando/actions/workflows/ci.yml/badge.svg)](https://github.com/Allrivenjs/mando/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/Allrivenjs/mando?label=release)](https://github.com/Allrivenjs/mando/releases/latest)
[![MIT license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[Español](README.md) · **English**

**mando** is a terminal dashboard (TUI) and command-line session manager for
AI coding agents: **Claude Code**, **Codex CLI**, **opencode**, **Gemini CLI**,
**Antigravity CLI** and **Cursor Agent**. It shows every session you have, by project and work
group, which ones are open and what they have cost; it resumes any of them,
runs several agents side by side in a single window, and reopens what was
open before you shut down. Linux and Windows, written in Rust.

![The mando window: the session list with two sessions on screen](docs/vista/ventana-4-dos-sesiones.png)

mando reads what each agent already stores on disk. It never runs an agent to
query it and never touches credentials. The only network use is a daily
check for a new mando release, which can be turned off.

> The interface and the full documentation are in Spanish. This page is a
> summary; the complete guide is the [Spanish README](README.md). Issues and
> pull requests in English are welcome.

## What it does

- **Every session in one list**, across all agents, by project and work
  group, with search: the open ones, the ones waiting for you and the ones
  that can be resumed.
- **Reopen yesterday's work**: `mando restore` reopens what was open before
  the last shutdown, each session in its folder with its conversation.
- **A single window** with the list on the left and the agents inside, driven
  entirely from the keyboard. Closing it closes nothing: every session keeps
  running and shows up again when you reopen it.
- **What you spend**: tokens and cost per session, project, group and day,
  the memory each agent holds, and what is left of the 5-hour and weekly
  limits.
- **Scheduled "continua"**: have mando type "continua" into a session at a
  given time, or when the usage limit is available again.
- **Clean up old sessions**: `mando clean` shows how much disk the saved
  sessions take and deletes the ones unused for months, after showing what
  would go.
- **Extensible**: plugins (`mando-<name>` on `PATH`), custom key bindings and
  JSON output for your scripts.

### Agents that delegate to agents

`mando lanzar "…"` opens another agent in its own session with a brief,
`mando esperar` returns what it delivers, and `mando flujo desarrollo "…"`
chains plan, code, tests and review. Roles, delivery formats and flows live in
`.mando/equipo.toml`. Run `mando guia --instalar` to give your agents a skill
that teaches them how to use it.

## Platform support

| | Linux | Windows |
| --- | --- | --- |
| List, search and group sessions; usage and cost | yes | experimental |
| The mando window, with sessions embedded | yes | experimental |
| Sessions in kitty windows, sidebar in kitty | yes | no (kitty does not exist there) |
| The watcher that records what is open | systemd user service | starts with your session |
| Memory per session | exact (PSS) | approximate |

Linux is where mando is used daily. **Windows is new**: what has been
verified and what has not is written down in
[docs/windows.md](docs/windows.md) (Spanish). macOS should build, but nobody
has tried it.

## Install

Prebuilt binaries for Linux and Windows (x86_64) are attached to every
[release](https://github.com/Allrivenjs/mando/releases/latest). Building it
needs a recent stable [Rust](https://rustup.rs).

### Linux

```sh
mkdir -p ~/.local/bin
curl -L https://github.com/Allrivenjs/mando/releases/latest/download/mando-linux-x86_64.tar.gz \
  | tar xz -C ~/.local/bin mando

mando setup --dry-run   # shows what would change
mando setup             # applies it
mando doctor            # checks everything is in place
```

The binary needs glibc 2.34 or newer (Ubuntu 22.04, Debian 12, Fedora 35 and
later). On an older system or another architecture, build it:
`cargo install --git https://github.com/Allrivenjs/mando mando`.

`mando setup` writes a starter config, enables kitty remote control (if you
use kitty) and installs a systemd user service running `mando watch`.
`mando setup --remove` undoes it. Without kitty, set `host = "mando"` under
`[terminal]` in the config and use `mando ventana`.

### Windows

In PowerShell (Windows Terminal recommended):

```powershell
$dest = "$env:LOCALAPPDATA\Programs\mando"
New-Item -ItemType Directory -Force $dest | Out-Null
Invoke-WebRequest https://github.com/Allrivenjs/mando/releases/latest/download/mando-windows-x86_64.zip -OutFile "$env:TEMP\mando.zip"
Expand-Archive -Force "$env:TEMP\mando.zip" $dest

& "$dest\mando.exe" setup --dry-run
& "$dest\mando.exe" setup
& "$dest\mando.exe" ventana
```

Add that folder to your `PATH` to type just `mando`. There, `mando setup`
creates `%APPDATA%\mando\config.toml` and registers the watcher to start when
you sign in (no administrator rights needed).

## Quick start

```sh
mando                 # the interface
mando ventana         # the single window: session list plus embedded agents
mando ls              # sessions, most recent first
mando new .           # a new session in this folder
mando agent codex     # default agent; add --dir <folder> for one project
mando open <id>       # focus an open session, or resume a closed one
mando restore         # reopen what was open at the last shutdown
mando usage           # tokens and cost
mando clean           # disk taken by saved sessions; --older-than 90d deletes old ones
mando limits          # what is left of the 5-hour and weekly limits
mando mem             # memory held by each open agent
```

In the single window, `ctrl+space` followed by a key reaches every command
(and shows the list of shortcuts); `alt+↑` / `alt+↓` switch sessions and
`alt+1…9` jump to one. In the session list: `enter` goes to a session or
resumes it, `n` starts a new one (it asks in which folder, offering the most
used ones; `ctrl+a` there switches agent), `r` restores, `/` searches and `q` quits (open sessions keep
running).

![The shortcut list](docs/vista/ventana-6-atajos.png)

## Agents

| Agent | Reads from | Resumes with |
| --- | --- | --- |
| Claude Code | `~/.claude/projects/**/*.jsonl` | `claude --resume <id>` |
| Codex | `~/.codex/sessions/**/rollout-*.jsonl` | `codex resume <id>` |
| opencode | `~/.local/share/opencode/opencode.db` | `opencode --session <id>` |
| Gemini CLI | `~/.gemini/tmp/<project>/chats/` | `gemini --resume <id>` |
| Antigravity CLI (`agy`) | `~/.gemini/antigravity-cli/conversations/<id>.db` | `agy --conversation <id>` |
| Cursor | `<root>/chats/<hash>/<id>/meta.json` | `cursor-agent --resume <id>` |

Everything is opened read-only. How well each one has been verified is in the
[Spanish README](README.md#agentes).

## Common questions

**How do I free the disk space taken by old Claude Code or Codex sessions?**
`mando clean` shows how much the saved sessions take per agent and how much of
it is older than 30 and 90 days. `mando clean --older-than 90d` lists what
would be deleted, by folder, and asks before deleting; `--dry-run` only
shows, `--yes` skips the question. It never touches a session that is open,
pinned, waiting to be restored or used in the last 15 minutes, and the usage
already counted stays in `mando usage`. Sessions of opencode, Antigravity and
Cursor are not deleted by mando.

**How do I manage many Claude Code (or Codex, Gemini CLI…) sessions at once?**
Run `mando ventana`: one window with the session list on the left and the
agents embedded next to it, two on screen if you want. Switch with `alt+↑/↓`
or `alt+1…9`. On Linux with kitty, each session can live in its own kitty
window or tab instead.

**Can I resume a session I closed, or get everything back after a reboot?**
Yes. Pick it in the list and press `enter` (or `mando open <id>`): mando
resumes it with the agent's own resume command, in the right folder.
`mando restore` reopens everything that was open at the last shutdown.

**How much have my sessions cost, and how much of my limit is left?**
`mando usage` sums tokens and cost per session, project, group and day from
what the agents store on disk. `mando limits` shows what is left of the
5-hour and weekly limits, and `mando mem` the memory each agent holds.

**Do sessions die when I close the window?** No. Each embedded session runs
under its own keeper process; closing the mando window leaves it running, and
it shows up again when you reopen the window.

**Does it work on Windows?** Yes, as an experimental port: the single window
runs on ConPTY with PowerShell or `cmd`, and every change is tested on a real
Windows machine in CI. See [docs/windows.md](docs/windows.md) (Spanish) for
what is and is not verified.

**Does it send my data anywhere?** No. mando reads the files your agents
already keep on disk, read-only, and never touches credentials. Its only
network request is a daily check for a new release (the version number of
the latest GitHub release; nothing about you is sent), off with
`[update] check = false`. `mando update` installs it. See [SECURITY.md](SECURITY.md).

## Contributing

Bug reports and ideas go to the
[issues](https://github.com/Allrivenjs/mando/issues); how to prepare a change
is in [CONTRIBUTING.md](CONTRIBUTING.md) (Spanish). What helps most right
now: trying mando on Windows and telling us what happened.

## License

[MIT](LICENSE).
