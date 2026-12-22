# MC Manager

![icon](assets/icon/icon.png)

A Minecraft server & mod manager for Windows with a modern, Minecraft-themed
UI, written in Rust ([eframe](https://github.com/emilk/egui/eframe)/egui).

Create "Minecraft installations" (client + optional dedicated server), find
everything via integrated mod databases (**Modrinth** always, **CurseForge**
with an optional API key), add mods and resource packs, hit **Play** — and
talk to a **local LLM** in the Chat tab that can do all of it for you.

## Features

- **Installations** — a 6-step wizard creates an installation: name,
  Minecraft version (latest release/snapshot or any old release), optionally
  a dedicated server, and mod/resource-pack selection along the way. The
  client files and the required **Java (Eclipse Temurin) are downloaded
  automatically** — nothing to install by hand. Java is managed by the app:
  one copy per Java version (8, 17, 21, …), shared by every installation
  that needs it, viewable/removable under *Settings → Java*.
  *Next* also adds what is still ticked in the mod and pack steps.
- **Import an existing Minecraft folder** — *Installations → Import
  existing folder…* (or the wizard's first step) takes a `.minecraft`
  folder, a launcher instance (CurseForge, Prism/MultiMC, Modrinth App,
  GDLauncher, ATLauncher) or a dedicated server folder. Folders in the
  launchers' usual places are listed for one-click picking; *Browse…* opens
  the folder dialog. The scan shows client vs. server, launcher, mod loader
  (Forge/NeoForge/Fabric/Quilt/Paper/Purpur/Spigot) and its version, the
  Minecraft version (and where it was found), the mods (names and versions
  read from the jars), resource/shader packs, configs and worlds. Every
  group, and every mod, pack and world, has its own checkbox. **IMPORT &
  CREATE** copies them into a new installation (server folders go to its
  `server/` folder with the dedicated server enabled) and never touches the
  original. Jars, `versions/`, `libraries/` and logs are not copied; MC
  Manager downloads its own. Installations with NeoForge, Forge or Fabric
  start with their mods (see *Mod loaders*); for other loaders the mods are
  kept but only vanilla starts. The chat assistant can
  do the same with `scan_minecraft_folder` / `import_installation`. To
  check a folder from the command line, run
  `cargo run --example scan_folder -- <path>`.
- **Mod loaders** — mods need the loader they are made for. MC Manager
  installs and starts **NeoForge** (Minecraft 1.20.2 and newer), **Forge**
  (1.17.1 and newer) and **Fabric** (1.14 and newer), for the game and the
  dedicated server. The server gets a copy of the installation's mods each
  time it starts. The loader is **picked for you**: the one that runs all the
  mods on your list, in the wizard, the mod browser and the chat. When a mod
  does not fit the others, you are told which one and why, with a button to
  switch to a loader (or, for a new installation, a Minecraft version) that
  all of them have a build for. An existing installation without a loader
  gets one together with its first mod, after saving a restore point. *Add
  Mod Loader* on the Installations tab does it for mods that came from
  elsewhere.
- **Restore points** — before a change that can break an installation, its
  mods, their settings and its worlds are copied. *Go back* on the
  Installations tab (or the chat) returns to that state, with or without the
  worlds, and can itself be undone. They are kept until you delete them.
- **Disk space** — installs, imports, updates and backups that would leave
  less than 512 MB free are refused before they start. A warning is shown
  while less than 5 GB is free.
- **Mod & pack search** — the Library tab searches **Modrinth** (and
  **CurseForge** when you add an API key in Settings) from inside the app.
  What you tick goes on a list that stays while you keep searching. You can
  also paste **links** to Modrinth or CurseForge pages, one after another or
  several at once. The mods your list needs are found and added too, on both
  sites. Add, remove and **update** mods and resource packs per
  installation. Nothing is updated on its own: *Update* first shows what would change, including the mods a new
  version needs, and saves a restore point before changing anything.
- **MineColonies without an API key** — MineColonies and the mods it needs
  come straight from their authors' own server (LDTTeam), for NeoForge on
  Minecraft 1.21.1. Pasted CurseForge and GitHub links to them work too.
- **Play** — one click launches the selected installation's client with a
  correctly built classpath, arguments and `options.txt`.
- **Dedicated server tab** — enable a server per installation (vanilla
  or with its mod loader, matching the installation's Minecraft version). Configure
  `server.properties` (port, level name, …), auto-accept the EULA, download
  the server jar, and start/stop the server with a live console.
- **Chat tab — an LLM that does things** — point it at any
  OpenAI-compatible endpoint (Ollama, LM Studio, …). The model calls the
  app's actions (create/delete installations, search & add/remove/update
  mods and packs, select, Play, start/stop server, backups, settings) with
  a confirmation step for destructive actions. Mods that a requested mod
  needs are added with it, and new installations get the loader that
  runs all their mods.
  "Set up a new installation with Sodium and Lithium" just works.
- **Backups** — every installation's *necessary* configuration is backed up
  automatically (at least once) and on demand (see below).
- **Minecraft look, modern layout** — a grass-block edge under the top bar,
  deepslate navigation with pixel-art icons, blocky beveled buttons with
  the classic text shadow, the Silkscreen pixel font for headings, and a
  two-column Installations view (list on the left, details + PLAY on the
  right). Every screen scrolls and keeps working down to ~1024×680.
- **Christmas theme** — from **November 12 to January 1** the app turns
  festive by itself: pixel snow falls behind the content, the grass edge
  gets snowy, a string of blinking lights hangs under the top bar, panels
  wear snow caps, the creeper logo wears a Santa hat, and along the bottom
  of the main pane Steve (Santa hat + Christmas sweater), a creeper with a
  scarf, a reindeer pig and a snow golem stand on a snow drift next to a
  decorated spruce with presents. *Settings → Appearance* switches it
  between *Automatic*, *Always on* and *Off* (the chat assistant can do
  that too: `holiday_theme` = `auto`/`on`/`off`). The snow pauses while the
  window is in the background.
- **Robust by default** — friendly error toasts with one-click retry,
  detailed logging to `data/logs/app.log`, and a sandboxed data directory
  layout (see below).

## Prerequisites

Nothing to install:

- **Windows 10/11 x64** (the app is developed on Windows; it also runs on
  Linux/macOS for development).
- **No Java** — the right Temurin runtime is downloaded on first use (on
  Windows and Linux) and shared between installations on the same Java
  version.
- **A display with a working OpenGL stack** (WGL on Windows, GLX on
  X11) — the UI is drawn with eframe's glow backend. Plain virtual or
  headless displays without a usable GL driver can hang at startup (see
  Troubleshooting).
- **Internet** is required for the initial downloads (client, Java, mods,
  server jar). After an installation is set up, Play and the server run
  from the local files.
- Optional: a local LLM server for the Chat tab (see below) and a
  CurseForge API key for CurseForge search (Modrinth works without any key).

## Quick start

1. **Run the app** — build it (below) or grab a prebuilt `mc-manager.exe`.
2. **Create an installation** — *Installations → New installation*: give it
   a name, pick a version (the newest release is preselected), tick
   *Dedicated server* if you want one. The client (and Java) download in
   the background.
3. **Add mods & packs** — *Library tab*: pick the installation, search
   (Modrinth by default), and click **Add** on what you like. Dependencies
   are pulled in automatically. (Or just tell the Chat tab.)
4. **Play** — select the installation and hit the green **Play** button.
   For a server: *Server tab → Start* and watch the console.

## LLM chat setup

*Settings → LLM*:

| Field      | Default                     | Notes                                              |
| ---------- | --------------------------- | -------------------------------------------------- |
| Base URL   | `http://localhost:11434/v1` | Any OpenAI-compatible `/v1/chat/completions` server |
| API key    | *(empty)*                   | Optional — local servers don't need one            |
| Model      | `default`                   | The model name the server expects                  |

**Ollama**: `ollama pull llama3.1` (or any tool-calling model), then run
`ollama serve` — the defaults already point at it.

**LM Studio**: start the local server (default port 1234), set the base
URL to `http://localhost:1234/v1` and the model to the loaded model's
name.

Then in the **Chat tab** just ask: *"Create an installation called SMP
with the latest release"*, *"Add Sodium and Lithium to SMP"*, *"Start the
server"*, *"Back up everything"*. Each action is shown in the chat as it
happens; destructive ones (delete installation, …) ask for confirmation
first. The chat falls back gracefully when the model ignores tool calling
(it can answer with a JSON action block instead).

## Data directory

Created automatically at startup: **`%LOCALAPPDATA%\MCManager`**
(Windows); `$XDG_DATA_HOME/MCManager` on Linux.

| Path                    | Contents                                                        |
| ----------------------- | --------------------------------------------------------------- |
| `settings.json`         | Application settings (LLM, backups, CurseForge key)             |
| `libraries/`            | Mojang client libraries (shared by all installations)           |
| `assets/`               | Minecraft assets + asset indexes                                |
| `natives/`              | Per-version client natives                                      |
| `java/<major>/`         | App-managed Temurin runtimes, one per Java major (shared)       |
| `servers/<version>/`    | Shared vanilla `server.jar` (one per Minecraft version)         |
| `loaders/<loader>/<version>/` | Mod loader installers and client files (shared)           |
| `restore-points/<installation>/` | Mods, settings and worlds saved before risky changes (never deleted automatically) |
| `mojang-cache/`         | Mojang version manifest cache                                   |
| `installations/<name>/` | One directory per installation: `mc-manager.json`, `config/`, `mods/`, `resourcepacks/`, `world/`, … |
| `backups/`              | Configuration backups (see below)                               |
| `logs/app.log`          | Application log (`MC_LOG=debug` for verbose)                    |

## Backups

Backups store **only what's necessary to recreate the installation's
configuration** — never the big or regenerable stuff (no jars, mods,
packs, worlds or logs):

- `mc-manager.json` (the manifest),
- `config/` (recursively, when non-empty),
- `options.txt` (when present),
- `server/server.properties` (when present).

Each backup is written to
`backups/<installation>/<UTC timestamp>/` with a `backup.json` manifest
(file list + SHA-256 + sizes). Auto-backup is **on by default** (Settings
→ Backups): each installation is backed up at least once a day. You can
also back up a single installation or all of them manually, list and
delete backups; the 10 most recent are kept and older ones are pruned.

## Troubleshooting

- **Window appears but stays blank; the log ends at
  `trying to create glutin Display with config: …`** — the display has no
  working OpenGL/GLX driver (typical of VMs without GPU passthrough, or
  broken software rendering). The app creates and maps the window, then
  blocks while creating the GL context, so nothing is ever drawn and the
  log shows no error. Verify the display first: `glxinfo` (Linux,
  `apt install mesa-utils`) or `dxdiag` (Windows). A different display /
  GPU driver resolves it.
- **Chat: "LLM unreachable" / connection errors** — is the LLM server
  actually running? Check the base URL (including the `/v1` part) and that
  the model name exists on that server. Ollama: `ollama list`. The error
  toast's *details* and `data/logs/app.log` show the full transport error.
- **First Play is slow / "Java not found" toasts** — the Temurin runtime
  (~45–60 MB, SHA-256 verified) downloads once per Java version: during
  *Create* in the wizard, or on the first Play / server start. Progress is
  shown on the installation; failures are in `logs/app.log`. An interrupted
  download is simply restarted next time (nothing half-installed is kept).
- **Server won't start** — check the console on the Server tab and
  `logs/app.log`. Usual causes: `eula.txt` (the app accepts it
  automatically — if you edited it, set `eula=true`), the port is already
  in use, or the server jar download was interrupted (disable and
  re-enable the server, or delete `servers/<version>/server.jar`).
- **Mod incompatibility / client crashes** — mods must match the
  installation's Minecraft version (and loader); the mod browser shows
  the compatible versions per mod. Duplicate mods from different sources
  are detected and refused. If a mod's dependencies can't be resolved,
  the error toast names them.
- **CurseForge search returns nothing** — CurseForge search requires an
  API key: *Settings → CurseForge API key*. Modrinth always works without
  a key. Some CurseForge authors only allow downloads on curseforge.com;
  those files can't be installed by the app (the browser says so).
- **A mod I know exists doesn't show up** — the browser only offers mods
  with files for the installation's Minecraft version. Name matches for
  other versions are listed under *Not available for Minecraft X*, with
  the versions (and loaders) they do support. Many big mods (e.g.
  MineColonies) live mainly on CurseForge, so add a CurseForge key too.
- **"Modrinth is not responding right now (HTTP 522)"** — a temporary
  outage on the database's side. The app already retries such errors
  (gateway errors, timeouts, rate limits) twice; click *Retry search* a
  moment later.

## Development

```sh
cargo build          # debug build
cargo run            # run the app
cargo test           # full test suite (fully offline, see below)
```

Quality gates (all offline):

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### UI screenshots (no GPU needed)

`src/ui/screenshot.rs` is a test-only software rasterizer for egui frames.
It renders every main screen (installations, library, server, chat,
settings, wizard, dialogs, toasts — plus `2x_xmas_*` with the Christmas
theme forced on) of a temporary data directory to PNGs:

```sh
cargo test --release --bin mc-manager screenshots -- --ignored
# → target/screens/*.png   (SHOT_W / SHOT_H env vars change the size)
```

### App icon

`assets/icon/icon.png` (256×256) and `assets/icon/icon.ico`
(16/32/48/64/256) are generated by a committed, reproducible script:

```sh
cargo run --features icon-gen --bin make_icon
```

(`scripts/make_icon.rs` draws a 16×16 pixel-art grass block with a creeper
face and writes valid PNG/ICO files by hand — no image tools needed; its
unit tests decode the output to verify it.) The window/taskbar icon is
loaded at runtime from `icon.png` **next to the executable** when present
(ship `icon.png` alongside the exe to restyle a build without
recompiling), falling back to the copy embedded via `include_bytes!`.
On Windows, `build.rs` embeds `icon.ico` plus file version metadata into
the exe itself.

### Windows installer (one command, from Linux)

```sh
./build-win.sh
```

This cross-compiles the release exe for `x86_64-pc-windows-gnu` and writes
everything to `dist/`:

| File                                 | What it is                                   |
| ------------------------------------ | -------------------------------------------- |
| `MCManager-Setup-<ver>.exe`          | Installer (NSIS), what you give to users     |
| `MCManager-<ver>-windows-x64.zip`    | Portable zip: unzip and run `mc-manager.exe` |
| `windows/`                           | The unpacked app folder                      |
| `SHA256SUMS.txt`                     | Checksums of the two files above             |

If the mingw-w64 cross toolchain or NSIS (`makensis`) aren't installed, the
script downloads them into `.tools/` on Debian/Ubuntu (`apt-get download`
plus `dpkg -x`, no root needed). Options: `--skip-build` (package the exe
that's already built), `--no-installer`, `--no-zip`, `--no-bootstrap`.

The installer script is `installer/windows/mc-manager.nsi`. The installer:
- installs for the current user only, with no admin prompt, into
  `%LOCALAPPDATA%\Programs\MC Manager`
- adds a Start menu shortcut, plus an optional desktop shortcut
- shows up in *Apps & features* so it can be uninstalled from there
- asks you to close the app when upgrading over a copy that is running
- offers to start the app at the end
- supports silent installs with `/S` and a custom folder with `/D=<dir>`

Uninstalling keeps your data in `%LOCALAPPDATA%\MCManager` unless you say
yes when asked to delete it. A silent uninstall always keeps it.
Release builds use the Windows GUI subsystem, so no console window opens.

### Windows release build

On a Windows machine (MSVC toolchain):

```sh
cargo build --release        # → target\release\mc-manager.exe
```

Cross-compiling from Linux/macOS to `x86_64-pc-windows-gnu` works too —
you only need the rustup target and a mingw-w64 C cross toolchain
(`ring` compiles C code, so a plain `rustup target add` is not enough):

```sh
rustup target add x86_64-pc-windows-gnu
# Debian/Ubuntu: apt-get install binutils-mingw-w64-x86-64
cargo build --release --target x86_64-pc-windows-gnu
# → target/x86_64-pc-windows-gnu/release/mc-manager.exe
```

`build.rs` detects the target via the `TARGET` environment variable and
uses the mingw-w64 `windres` for the resource embedding when
cross-compiling (a Windows host uses the SDK's `rc.exe` through winres).
Note: cross-built gnu exes are PE32+ like MSVC builds, but if you ever hit
odd runtime behaviour, prefer a native MSVC build on Windows.

### Testing

The suite is fully offline by design: unit tests cover every core module
(Mojang JSON parsing against recorded fixtures, client installer, mod
install/dependency resolution, launcher arguments, server state machine,
backups, LLM client against an in-process mock server, action dispatcher,
toast queue, friendly-error mapping, icon generation); integration tests
run the full product lifecycle headlessly (`tests/integration/`) and a
real chat round-trip against a mock LLM server. Live tests
(`tests/*_live.rs`) hit the real network and are `#[ignore]`d:

```sh
cargo test --test modrinth_live -- --ignored     # real Modrinth API
cargo test --test ldtteam_live -- --ignored      # MineColonies from its authors' server
cargo test --test server_process_live -- --ignored  # boots a real server
cargo test --test loader_live -- --ignored     # real modded game + server (needs a display; LOADER_LIVE=fabric)
# …see the test section of the git history / tests/ for the full list
```
