#!/bin/sh
# Install MC Manager for the current user (no root needed), or update an
# existing installation. Run it from the unpacked release folder.
#
#   ./install.sh               install or update
#   ./install.sh --uninstall   remove the app; your data is kept
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
app_dir="$HOME/.local/opt/mc-manager"
bin_link="$HOME/.local/bin/mc-manager"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
desktop_file="$data_home/applications/mc-manager.desktop"

case "${1:-}" in
  "") ;;
  --uninstall)
    rm -f "$bin_link" "$desktop_file" "$app_dir/mc-manager" \
      "$app_dir/icon.png" "$app_dir/README.md"
    [ ! -d "$app_dir" ] || rmdir "$app_dir"
    echo "MC Manager was removed. Your data is still in $data_home/MCManager"
    exit 0 ;;
  *) echo "usage: $0 [--uninstall]" >&2; exit 2 ;;
esac

mkdir -p "$app_dir" "$(dirname "$bin_link")" "$(dirname "$desktop_file")"
for file in mc-manager icon.png README.md; do
  # Renaming also works while the old version is running.
  cp "$here/$file" "$app_dir/$file.new"
  mv -f "$app_dir/$file.new" "$app_dir/$file"
done
chmod 755 "$app_dir/mc-manager"
ln -sf "$app_dir/mc-manager" "$bin_link"
cat > "$desktop_file" <<ENTRY
[Desktop Entry]
Type=Application
Name=MC Manager
Comment=Minecraft server and mod manager
Exec="$app_dir/mc-manager"
Icon=$app_dir/icon.png
Categories=Game;
StartupWMClass=mc-manager
ENTRY
echo "MC Manager is installed. Start it from your application menu, or run $bin_link"
