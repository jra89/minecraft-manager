# MC Manager

![icon](assets/icon/icon.png)

A Minecraft server & mod manager for Windows and Linux with a modern, Minecraft-themed
UI, written in Rust ([eframe](https://github.com/emilk/egui/eframe)/egui).

Create "Minecraft installations" (client + optional dedicated server), find
everything via integrated mod databases (**Modrinth** always, **CurseForge**
with an optional API key), add mods and resource packs.
Talk to a local LLM in the Chat tab that can do all of it for you.

![MC Manager's Installations tab with the Christmas theme](screenshot.png)


## Quick start

1. **Install the app** - from the
   [latest release](https://github.com/jra89/minecraft-manager/releases/latest):
   on Windows run `MCManager-Setup-<ver>.exe`; on Linux unpack
   `MCManager-<ver>-linux-x64.tar.gz` and run `./install.sh`. Neither needs
   administrator rights. Or build it yourself (below).
2. **Create an installation** — *Installations -> New installation*: give it
   a name, pick a version (the newest release is preselected).
3. **Add mods & packs** - *Library tab*: pick the installation, search
   (Modrinth by default), and add what you like. Dependencies
   are pulled in automatically.
4. **Give it more memory (optional)** - *Installations -> Edit*: choose how
   much RAM the game and its dedicated server may each use. The default is
   2 GB, or 4 GB with a mod loader; large mod packs often need 6 to 8 GB.

### When something breaks

- *Installations -> Scan & Repair* looks for mods that are installed twice,
  damaged files and files that are not listed. It shows what it would do and
  saves a restore point first. Of a duplicate, the newest version for your mod
  loader stays. You can also ask the assistant in the Chat tab to do it.
- *Installations -> Back Up* saves the mods, their settings and all worlds;
  *Restore Backup* goes back to that, or to what was saved before an update, a
  repair or a change by the assistant.

MC Manager looks for a new version of itself when it starts and every hour, and
shows a banner when there is one.

### Worlds you played with your Minecraft account

MC Manager does not log in, so it makes up a player for each installation. In
an imported world you would be a stranger, for example to your own MineColonies
colony. An import therefore continues as the player it finds in your
single-player worlds. If it finds several, or you imported before this was
added, pick yourself under *Installations -> Edit -> Play as*.


## Development

```sh
cargo build          # debug build
cargo run            # run the app
cargo test           # full test suite (fully offline, see below)
```


### Release packages

```sh
./build.sh
```


