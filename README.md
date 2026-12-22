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


