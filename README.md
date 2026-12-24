# Omarchy Thermostat

Your Nest thermostat in the [Omarchy](https://omarchy.org) bar. One icon shows whether it's heating, cooling, idle or in Eco; click it for the dial.

- Drag or scroll the ring, or use − and +.
- Right-click the icon to show or hide the temperature beside it.
- Several thermostats sit side by side at the top; click one to control it.
- Heat, Cool, Auto, Off, Eco and the fan are one click each.
- Talks only to Google, with your own credentials, kept in your system keyring.

## Install

```bash
git clone https://github.com/znayer/omarchy-thermostat.git
cd omarchy-thermostat
./install.sh
omarchy bar put znayer.thermostat --section right
```

It needs Rust 1.90 or later, or mise to fetch it. To update, `git pull` and run `./install.sh` again. `./install.sh --uninstall` removes it.

To look around without a Nest, turn on the demo:

```bash
omarchy bar set znayer.thermostat demo true --json
```

## Connect your Nest

Click the widget, or run `thermostat login`. Google has everyone set up their own access: about 15 minutes, and $5 once, paid to Google. The command lists the steps.

To sign in again later, `thermostat login --renew` skips the setup and the page for picking thermostats.

## Commands

```bash
thermostat status
thermostat set 72          # or 68 75 in Auto
thermostat mode heat       # cool, auto, off
thermostat eco on
thermostat fan 30m
thermostat logout
```

Add `--json` for scripts, or `--demo` to try them on simulated thermostats.

## Good to know

- It reads the temperature every 5 minutes and when you open the card. Change that with `omarchy bar set znayer.thermostat refreshMinutes 10 --json`.
- Google allows only a few changes a minute, so a change is sent once you stop clicking.
- Google allows this access for personal use only.

## Credits

The engine comes from [Thermo](https://github.com/IronsideXXVI/thermo) by IronsideXXVI (at `8fddb89`), and the dial is modelled on its. If you want a full app, use that. Both are [MIT](LICENSE).

Unofficial; not made or endorsed by Google. Google Nest is a trademark of Google LLC.
