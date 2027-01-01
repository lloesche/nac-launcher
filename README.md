# nac-launcher

A launcher and a small app framework for the Continental NAC head unit (Wave 2, firmware
21.08.90.52) in Peugeot, Citroën and DS cars. The launcher takes the place of the web browser behind
the unit's Connect Apps button and starts apps of our own.

> **In development.** Nothing here has run in a car yet.

## How it works

- **Two small changes on the system partition:** a systemd drop-in that starts the launcher instead of
  the browser, and two exchanged numbers in `/etc/windowmanager.conf`, so that apps can use the top
  screen. The installer makes both and takes both back. Everything else is on the eMMC.
- **One folder per app,** `/mnt/mmc_ovip_rw/apps/<name>.app/`, with the program, an icon and
  `app.toml` (and persistent settings under `/mnt/mmc_ovip_rw/settings/<id>.toml`):

  ```toml
  id = "start-stop-stopper"
  version = "0.1.0"
  name = "Start/Stop Stopper"
  icon = "icon.png"
  program = "start-stop-stopper"
  kind = "task"
  on_boot = false
  on_ignition = true
  ```

- **The launcher** shows the icons, starts the apps and hands them the window. Apps start only after
  the unit has finished booting. Once ready, the launcher also allows outgoing IPv4 connections (and
  their replies) in memory for all programs on the unit, the unit's own included, so apps are not
  limited to the stock web ports. Ports 111 and 2049, all of IPv6, more than ten simultaneous
  connections over the telematics box, and unsolicited incoming connections stay blocked. Nothing is
  saved to flash: the change lasts until the next restart, even if the launcher is removed before
  that.
- **systemd** watches the apps and the launcher, and starts them again when they hang or crash.

## Installing

Ready-to-use archives for Windows, Linux, and macOS are published on the
[Releases](https://github.com/lloesche/nac-launcher/releases) page. Each archive contains a single
`nac-launcher-install` program with the launcher, unit runtime libraries, and bundled apps built in,
together with all licences and `SOURCES.txt`. Releases have a version of three numbers (`0.1.0`). The
pre-release `latest` is built from `main` after every change and has a fourth one that counts up
(`0.1.0.57`).

Later updates need no PC: the launcher's `App info` page checks for them when asked, and has a release
channel for the launcher and for each app, `Stable` (the releases) or `Development` (`latest`).

Connect your PC to the unit (by default the unit's Wi-Fi hotspot at `172.31.254.1`; pass `--host`
and `--port` for another address such as `192.168.4.2` or an emulated unit):

```sh
nac-launcher-install install     # install or update the launcher, runtime, and bundled apps
nac-launcher-install status      # show what is installed, its version, and whether it is running
nac-launcher-install uninstall   # restore the original browser and remove bundled files
```

After the first installation, restart the unit: hold its phone button for 10 seconds, then let go.
Until then, `Connect Apps` can be black or grey, and apps can't use the top screen.

`uninstall` restores `/etc/windowmanager.conf` and removes the systemd drop-in, the launcher, its
runtime libraries, and the apps bundled with the installer. Any apps you added yourself under
`/mnt/mmc_ovip_rw/apps/` are kept.

## Parts

| Part | What it is |
|---|---|
| launcher | runs on the unit in place of the browser |
| `nac-apps` | shared app folder layout, manifest parsing, locking, tidying, update, and revert |
| `nac-app` | the Rust library for apps: main loop, screens, drawing, the car's signals |
| installer | sets a unit up over SSH from a PC, and undoes it |
| apps | Start/Stop Stopper switches Stop and Start off every time the ignition comes on; Van Diesel and Light Foot are dashboards for the top screen; Drive-in for Plex plays films and series from the user's own Plex server on the touchscreen, with a button that moves the film to the top screen |

[nactwin](https://github.com/lloesche/nactwin), an emulator of the head unit, is where all of this is
developed and tested.

Drive-in for Plex isn't an official Plex app, and Plex has nothing to do with it. Plex is a trademark of Plex
and used under a license.

## Building

Install both ARMv7 targets and fetch the pinned glibc 2.36 runtime/sysroot and Zig toolchain once:

```sh
rustup target add armv7-unknown-linux-musleabihf armv7-unknown-linux-gnueabi
make glibc
make zig
```

After that, `make` builds everything: the launcher and the apps for the unit, and the installer for
the computer it runs on, with all of them inside.

## Licence

[MIT](LICENSE)
