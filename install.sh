#!/usr/bin/env bash
# Builds the thermostat command and puts the widget on the Omarchy bar. No root needed.
#   ./install.sh              install, or update after a git pull
#   ./install.sh --uninstall  remove both
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bin="$HOME/.local/bin/thermostat"
id="znayer.thermostat"
plugin="$HOME/.config/omarchy/plugins/$id"

if [[ "${1:-}" == "--uninstall" ]]; then
  [[ -x "$bin" ]] && "$bin" logout || true
  omarchy plugin disable "$id" || true
  [[ -L "$plugin" ]] && rm "$plugin"
  rm -f "$bin"
  echo "Uninstalled. Your project and client IDs are still in ~/.config/omarchy-thermostat."
  exit 0
fi

if cargo --version &>/dev/null; then
  cargo=(cargo)
elif command -v mise >/dev/null; then
  cargo=(mise x rust@stable -- cargo)
else
  echo "This needs Rust 1.90 or later: omarchy install dev env rust" >&2
  exit 1
fi
if [[ -e "$plugin" && ! -L "$plugin" ]]; then
  echo "$plugin is already there and isn't a link to this folder, so it was left alone." >&2
  exit 1
fi

"${cargo[@]}" build --release --locked --manifest-path "$repo/Cargo.toml" --target-dir "$repo/target"
install -Dm755 "$repo/target/release/thermostat" "$bin"
mkdir -p "$(dirname "$plugin")"
ln -sfn "$repo/plugin" "$plugin"
# The shell keeps a plugin's code until it restarts.
omarchy restart shell || true
echo "Installed. Put it on the bar with: omarchy bar put $id --section right"
