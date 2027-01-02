# Design

What runs on the unit, and what happens when something goes wrong. What an app looks like in Rust is in
[`api.md`](api.md), the rules behind it all in [`CLAUDE.md`](../CLAUDE.md).

## Parts

| Crate | Runs on | What it does |
|---|---|---|
| `crates/nac-dbus` | unit | D-Bus that never blocks: calls with a time limit, signals, and objects of our own |
| `crates/nac-apps` | unit, PC | app folder layout, `app.toml` parsing, locking, tidying, update, and revert |
| `crates/nac-http` | unit, PC | blocking HTTP/1.1 keep-alive client over `rustls` and `ring`, with strict timeouts and limits |
| `crates/nac-draw` | unit, PC | what an app draws with, and the renderers that turn it into a picture |
| `crates/nac-app` | unit | the library for apps: the loop, health, the car, the screens |
| `crates/nac-launcher` | unit | the launcher, built on the three above |
| `crates/nac-launcher-install` | PC | installs and removes the launcher over SSH |
| `crates/nac-launcher-setup` | unit | small static program copied and run by `nac-launcher-install` |
| `apps/start-stop-stopper` | unit | switches Stop and Start off |
| `apps/van-diesel` | unit | racing dashboard on the top screen |
| `apps/light-foot` | unit | eco dashboard on the top screen |
| `apps/drive-in` | unit | films and series from the user's own Plex server, on the touchscreen or the top screen |

Each app contains its own copy of the library: updating one app never breaks another. Using the
library is optional; any program that behaves as the unit file below expects is an app, too.

## An app on the unit

Apps and settings live in two folders on the eMMC:

```
/mnt/mmc_ovip_rw/apps/
    van-diesel-0.2.0.app/     live; the only kind the launcher shows
    van-diesel-0.1.0.bak/     the version before, one at most
    van-diesel-0.3.0.stg/     being put in place
/mnt/mmc_ovip_rw/settings/
    van-diesel.toml           stays through each update and each way back
    launcher.toml             the launcher's own settings
```

A folder's name in `apps/` means nothing except its ending (`.app`, `.bak`, or `.stg`). Folder
names and `program` names must contain only `[A-Za-z0-9._+-]` so they are safe in systemd unit
files without quoting or `%` expansion; anything else is skipped and logged. The app's `id`
(`a-z`, `0-9`, `-`, with `launcher` reserved) and version (`MAJOR.MINOR.PATCH`, with a fourth number
in development builds) stand in `app.toml`:

```toml
id = "start-stop-stopper"
version = "0.1.0"
name = "Start/Stop Stopper"
icon = "icon.png"                # 96x96, PNG with transparency
program = "start-stop-stopper"   # in this folder
kind = "task"                    # "task": does one thing and exits. "top": top screen. "window": touchscreen window
on_boot = false                  # may start when the unit has booted
on_ignition = true               # may start at every ignition on
```

`on_boot` and `on_ignition` say what makes sense for the app; the user's switch in the launcher
decides whether it happens. Unknown keys are ignored, so that newer apps run on older launchers. A
folder with a broken `app.toml` is skipped and logged.

The launcher shows `.app` folders only. A `.stg` folder is never run and never deleted by the
launcher (an install may be in progress).

- **Updating without a gap.** All components that move app folders share one advisory lock
  (`/mnt/mmc_ovip_rw/apps/.lock`); if the launcher cannot acquire it at startup, it scans read-only
  without tidying. A staged `.stg` package with a bad `id`, `version`, or `program` is refused
  before touching the live folder. An update renames `.stg` to a free `.app` folder (choosing a
  trailing `-<N>` higher than all existing folders of the same `(id, version)` regardless of their
  names), deletes any preexisting `.bak` (removing `app.toml` last so a half-deleted backup stays
  recognizable), and then renames the old `.app` to `.bak`. There are never two `.bak` folders. If
  power fails between renames, two `.app` folders exist for the same `id`: the higher version wins
  (breaking equal versions by the higher trailing number, never by modification time), any older
  `.bak` is deleted first, and the demoted `.app` moves to `.bak` so it always beats an older
  backup even after a revert. An update to an older version that is cut off there hasn't happened,
  and can be tried again. A `.bak` with no live `.app` is left untouched and never shown.
- **Going back (revert).** The launcher stops the app, renames `.bak` to a free `.app` folder, and
  then renames the previous `.app` to `.bak`. If power fails in between, the higher version still
  wins on the next start, so nothing happened and the driver can try again. Running the same swap
  a second time goes forward again.

A third kind, `kind = "window"`, is a long-running app with an 800×425 window on the touchscreen. It
lives on while its window is closed. An app can draw on the CPU (`nac_app::window`); one that
displays video, as Drive-in does, is a dynamic `gnueabi` program and draws on the GPU
(`nac_app::gles_window`) using the same off-main-loop worker thread as the top screen
(`nac_draw::top_screen`) with a 2-texture NV12 shader and cached UI overlay FBO. The launcher and
`nac-app` coordinate handover over `/run/nac-launcher/window.sock` (`SHOW`, `RELEASE`, `COVERED`,
`RELEASED`): the launcher destroys its own Wayland surface before sending `SHOW`, the app destroys
its surface (and waits for the GPU worker to confirm hidden) before replying `RELEASED`, and if an
app crashes (socket EOF) or hangs on `RELEASE` (2 s timeout) the launcher stops a hung app and
reclaims the touchscreen by itself.

Sound ownership uses the same `/run/nac-launcher/window.sock` channel (`SOUND ON` / `SOUND OFF`
from app to launcher; `SOUND PLAYING` / `SOUND PAUSED` / `SOUND LOST` from launcher to app). The
launcher queues for `com.contiautomotive.internet` on the system bus (following `NameAcquired` and
`NameLost`), waits until the unit has booted before contacting `AudioManager`, addresses
`AudioManager` only by its current unique bus name with `NO_AUTO_START` and at most one call in
flight, answers `GetSources` and `AsyncSetSourceState`, and treats `GetListMainConnections` as the
single source of truth (`CS_CONNECTED` -> `SOUND PLAYING`, `CS_SUSPENDED` -> `SOUND PAUSED` while
keeping the app wanted, absent -> `SOUND LOST`). At most one `AudioManager.Connect(54, 1)` is sent
per `SOUND ON`; if source 54 disappears before reaching `CS_CONNECTED` (for example because the user
picked the radio again), the app receives `SOUND LOST` without stealing sound back. When a second
app requests `SOUND ON`, the newest app wins: the first receives `SOUND LOST` and ownership
transfers to the second without disconnecting `AudioManager`. When nobody wants sound, any remaining
source 54 is disconnected with growing pauses between rounds after the first so the radio returns.

App contract for PulseAudio playback: `AudioManager` only completes `SRC_INTERNET_STEREO` once it
finds a matching PulseAudio client, and it matches the *client's* property list rather than the
stream's. An app therefore sets `application.process.binary=internet` on its PulseAudio context
before connecting, opens its stream paused (corked), then sends `SOUND ON`, and uncorks the stream
only after receiving `SOUND PLAYING`. On `SOUND PAUSED` or `SOUND LOST`, the app corks its stream.
Only a film on the top screen goes on after `SOUND LOST`: its stream, which sets its pace, stays
uncorked and carries silence. After `SOUND LOST`, an app must never send `SOUND ON` again
automatically, only when the user chooses to resume. Sending `SOUND ON` without a matching PulseAudio
stream ends in `SOUND LOST` after the 3 s connect timeout and restores the radio.

A window app borrows the top screen over the same channel. It asks with `TOP ON`; the launcher stops
a running dashboard, waits until it is gone, and answers `TOP YOURS`, and only then does the app open
the screen. With `TOP LOST` the launcher takes it back, or refuses it, because the user tapped a
dashboard or another window app asked. The app answers `TOP OFF` once its picture is gone, and is
stopped if that takes longer than 8 seconds: an app that is still opening the screen needs about 5
and can't be interrupted. It also sends `TOP OFF` when it no longer wants the screen, and the end of
its connection counts as that. After a restart of the launcher, an app that has the screen says
`TOP ON HELD`. That isn't a new wish: a dashboard chosen in the meantime wins.

## The library

### The loop

One `poll` over all connections with a time limit, and nothing else that waits. The two things that can
take long, drawing on the top screen and flushing files, have a thread each. It takes a
limited number of messages per round, so that a flood can't starve the rest. Each round that has done
its work may send `WATCHDOG=1`, at most every two seconds: a hung app misses it. The loop ends within a
round on SIGTERM, and when `/run/prohibit_service_start` appears, with which the unit announces its
shutdown.

A dashboard gets a steady beat of 30 steps a second. A picture is recorded first and compared with the
one before; only a different one is drawn and shown. After the app was hidden or its size changed, the
picture is always drawn.

All times are from the monotonic clock. The unit sets its wall clock some time after boot.

### Health

An app is `Ok` or `Degraded(text)`. Both keep it running; the text goes to systemd as `STATUS=`.
Lost connections are reported this way by the library, before anything the app says.
A missing service or signal is never a reason to exit: a restart doesn't bring it back. A panic ends the
process with an exit code instead of a signal, systemd starts it again, and the panic's text is kept in
`/run/nac-launcher/<id>.panic`. Only one inside `catch_panic` is logged and the app goes on.

### The car

The unit's sensor service hands out the car's signals over a private connection. It has three habits
that decide how we use it:

- It reports a value only when it changes. So a value that hasn't come for a while isn't old, and there
  are no age limits.
- Right after we subscribe, it sends what it remembers, which may be from before the ignition was last
  off. So the first message for each signal is a memory, not news.
- It answers 0 for a signal the car has never sent, and doesn't say so.

A value therefore counts if the service has reported a change since ignition on, or if it is what the
service remembers at least five seconds after ignition on, or after connecting if that was later. The
car repeats its state all the time, so by then the memory is current. Until then the value is unknown;
so it is while the ignition is off, without a connection, and where the car itself marks it as invalid.

The cluster's view is the exception: what the service remembers counts at once, or the navigation's map
would cover the app for five seconds at every start. An old view does no harm until the change comes,
and after the five seconds it is read again, in case that was lost.

The ignition is signal 334 (0 off, 1 on, 2 starting). 1 and 2 count at once, as the service never invents
them. 0 counts when it is reported as a change, or when it is still 0 five seconds after connecting: a
car that is on would have sent its state by then.

While the unit goes to sleep or wakes up, the service can lose a change of the ignition. So we also read
it: every second while it is off or unknown, and every ten seconds while it is on.

All signals stand in one table: name, number, how the bytes become a value, and whether the meaning is
confirmed in a car or only read from the firmware. The connection is opened again after 1, 2, 4 and then
every 10 seconds. The service is vital to the unit, which restarts itself when it crashes: what we send
to it is fixed and tested.

### Switches

The car's switches are buttons: a press toggles, and only the car knows the state. `ensure` does this:

1. Wait until the state is known. If it is the wanted one, end.
2. Press: send 1, wait 150 ms, send 0.
3. Wait up to 5 seconds for the wanted state. If it comes, end.
4. If the car still reports the other state, press again, three times in all. If the state is unknown or
   a fault now, don't press, but wait for it to become known.
5. Give up after 30 seconds, or when the ignition goes off. If a release is still owed then, two more
   seconds are for that.

A car that needs longer than 5 seconds to answer gets a second press, which can undo the first. The
unit's own menu gives up after one second, so this is accepted.

A button that stays pressed would be bad, so the release doesn't depend on the app: systemd runs
`nac-launcher --release` when it has ended in any way. While a release is owed, nothing else is sent. It
is tried again every 250 ms at most. An app has no other way to press anything.

### Drawing

`Canvas` records what to draw; a renderer makes the picture:

- **on the CPU** (`tiny-skia`): for the launcher's still page, into the memory shared with the unit's
  compositor, and for pictures on the PC;
- **on the 3D chip** (`femtovg` on OpenGL ES 2.0): for dashboards.

So the same code draws on the unit and into a PNG on the PC. Both renderers get text as outlines from
the same place, so that it looks the same; a test on an emulated unit compares them. The font is one we
may ship, contained in the program.

### Two kinds of programs

The launcher and the tasks are static (`armv7-unknown-linux-musleabihf`). They use none of the unit's
libraries, so they may pass numbers in the processor's floating point registers and calculate there:
drawing a page takes a fifth of the instructions that it takes with floating point in software. A
dashboard needs the unit's OpenGL library, and Drive-in also the ones for the video chip and for
sound. These pass numbers the old way, and Rust needs a newer glibc than the unit's: such an app
(`armv7-unknown-linux-gnueabi`) brings its own glibc and loader, in
`/mnt/mmc_ovip_rw/launcher/glibc`, used by nothing else on the unit. The build sets the
program's loader and its `DT_RPATH` (not `DT_RUNPATH`, which the libraries it loads wouldn't
inherit).

### The top screen

The unit's window manager decides who draws on the top screen: each client has a channel with a
priority. The library uses the free channel `WMDM`, never the camera's (`RVC`). It follows the
instrument cluster's wish (CAN `0x2D7`):

| The cluster wants | Then |
|---|---|
| full view (its *Navigation* view) | the app draws 768x400 |
| half view (*Personal*, with navigation as a field) | the app draws 384x400 |
| a pop-up | the library hides the app, so that the navigation can show its turn |
| nothing (all other views) | the app is hidden and doesn't draw |

A hidden app keeps running and is updated as always; its tile on the launcher's grid stays marked as
running. The navigation's map stays alive behind the app and is back when
it ends.

Only one client may draw at a time, the one with the lowest number in `/etc/windowmanager.conf`. The
navigation has 2 and always wants the screen, `WMDM` has 3. The installer therefore exchanges these
two numbers. The navigation is then told to stop drawing while an app of ours has the screen, and to go
on when it ends. The window manager reads the file only when it starts, early in the boot, so the
change counts from the next boot on.

The navigation does stop, but not at once. It asks for the screen only when its app tells it the
cluster's view, which is once per change of that view, and goes by the answer until the next time.
Told in between that it may no longer draw, it goes on over our picture. Once it was refused, it
stays away even after we have left, and the screen is black. Which of us is first after a change of
the view is a matter of chance, so the navigation's pop-up could stay away, too.

The library therefore repeats the app's call, `SetMapViewMode` on the system bus, with the view that
the cluster has at that moment. The navigation then asks again and gets the right answer. If that is
no, the window manager tells us again that we may draw, and the library draws the picture anew, over
the navigation's last one, even if it hasn't changed. The navigation can still draw one more map after
that, so while an app is visible, the library draws an unchanged picture again once a second. The
library makes the call 0.3 seconds after the last change of the cluster's view, or of ours: the
app's picture was shown or hidden, or the screen was given back. So it hardly ever carries a view
that the cluster has just left, and if it does, that change brings the next call. While the cluster
shows nothing of the unit, there is no call. An app that ends makes its last call at once if its
connection is ready. One that crashed can't, so the launcher makes the call seven seconds after an
app with the top screen has gone; before that, the window manager still keeps the screen for it.
Nothing waits for these calls, and if one fails, the next change brings the next one.

A call to the window manager can take six seconds if it doesn't answer, and drawing takes time, too. So a
thread of its own owns the window manager, OpenGL and the renderer. The loop hands it the wanted view
and the newest recorded picture, and never waits for it. If that thread is stuck for fifteen seconds, the
loop stops answering the watchdog, and systemd starts the app again.

### Keeping things

`Store` keeps one plain TOML file per app in `/mnt/mmc_ovip_rw/settings/<id>.toml` (mode `0600`,
for root only), keyed by the app's `id` (passed by the launcher in `NAC_APP_ID`), so settings
survive every update and revert. The launcher's own settings live in `settings/launcher.toml` with
per-app `app-id = bool` entries under `[on_boot]` and `[on_ignition]` (the older `[autostart]` table
is kept untouched for older launchers and used as a fallback), and the release channels in
`launcher_channel` and, per app, under `[channels]`. If `NAC_APP_ID` is not set (e.g. a binary
started by hand),
`Store` logs that and keeps settings in memory only. Unknown keys are ignored and missing keys take
their defaults so an older version can read what a newer one wrote. Writes go to a new temporary
file (removing any leftover first), flushed, renamed over the old one, and the folder flushed.
After a power cut there is the old or the new version. Flushing can take seconds, so a thread of
its own does it, never the loop. It writes at most once a minute, whatever the app does. A file
that can't be read counts as missing and is logged.

## The launcher

It keeps no picture of its own of what the apps are doing. systemd knows that, and the launcher asks: once
a second while its page is shown or something is waiting to start, else every five seconds. So a
launcher that was started again goes on exactly like one that has just been started.

1. **Start.** The unit starts it at boot in place of the browser. If `/run/prohibit_service_start`
   exists, it exits. Else it takes the bus name `conn.brw.Browser1000000` before anything else: the unit
   only watches over a program that has it. If the name is taken, another launcher runs, and it exits.
   Then it counts this start (safe mode, below) and answers the portal, which lights the button. The
   answers depend on nothing else, so a late compositor doesn't hold them up.
2. **Wait.** No app starts by itself before the unit's node state is 5 (fully operational) or higher; it
   goes on to 7 later. The launcher asks once a second until then. If it hasn't come three minutes after
   the unit's boot, apps start anyway.
3. **Outgoing network.** Once the unit is ready, the launcher starts a short one-shot systemd unit
   (`nac-firewall.service`, bounded to 10 seconds) that reads the IPv4 `filter` table with
   `iptables-save -t filter` and applies any missing pieces in one `iptables-restore --noflush`
   call: setting the `OUTPUT` policy to `ACCEPT`, appending `-A INPUT -m state --state
   ESTABLISHED,RELATED -j ACCEPT`, and appending `-A OUTPUT -m conntrack --ctdir REPLY -j DROP`.
   This holds for all programs on the unit, including the unit's own, so apps can open outgoing
   IPv4 connections beyond the stock web ports while the incoming filter (including replies to
   unsolicited connections on ports 80 and 443), ports 111 and 2049, the ten-connection limit over
   the telematics box, and all of IPv6 stay blocked. Nothing is saved to flash: the change lasts
   until the next restart, even if the launcher is removed before that.
4. **Autostart.** What has to start stands in a queue. When the unit is ready for the first time, the
   `on_boot` apps go into it, and when the ignition is found on and wasn't before, the `on_ignition`
   ones. That counts for an ignition that was on before the launcher looked, too. When it goes off,
   those that still wait are dropped, and running tasks are stopped. The next app starts when the one
   before is ready or has ended, or after 20 seconds. One that is running isn't started again; one that
   is just stopping is.
5. **The pages.** The main page is a scrollable icon grid (three columns, two visible rows) with
   the app's name underneath. A running app is marked on its icon with a mint dot and a mint bar
   under the name; a small subtitle and matching badge appear only for `"Starting…"`, `"Stopping…"`,
   or an error. A tap on a tile starts the app, or stops it if it is starting or running (for a
   `window` app, tapping while running opens its window without restarting it). At the
   bottom right sits `"App info"`, which opens a scrollable list (three visible rows, with
   `Launcher` first) showing each app's name, `"On boot"` / `"On ignition"` switches (only where
   `app.toml` allows them), update status, release channel, installed version, and the way back.
   While an app is starting, running, or waiting in the queue (and not being updated or reverted),
   a `"Stop"` button appears in its row (never in `Launcher`'s row); tapping it dequeues or stops
   the app (`SIGTERM`, 3 s, `SIGKILL`) and shows `"Stopping…"` until it is gone, without restarting
   it automatically.
   - Each row has a **release channel**, `Stable` (the newest tagged release) unless the user chooses
     `Development` (the pre-release `latest`, built from `main` after every change). A tap on it opens
     a menu with both, which takes all touches: one outside of it only closes it, and a drag closes
     it and scrolls the list. The channel can't be changed while its own row is being updated.
   - `"Check for updates"` at the bottom fetches the manifests of both channels,
     `https://nacapps.opensourcery.eu/stable.toml` and `development.toml`, over HTTPS. Nothing
     touches the network until tapped; before a check, status cells stay blank. Each manifest is kept
     in RAM (`/run/nac-launcher/update-<channel>.toml`) until the next check or restart of the unit,
     so that another channel changes its row at once. If one of them can't be fetched, its rows show
     no status and the footer says why in a few words; the other channel's rows aren't affected.
     That a channel has no build yet is only said if a row would be updated from it.
   - A bundled app and the launcher offer `"Update"` if the version in their channel's manifest is
     another than the installed one, newer or older: an older one is the way from development back to
     stable. Otherwise they are `"Up to date"`. An app that isn't installed but in one of the
     manifests has a row as well, with `"Install"` if its channel has it. Apps that the installer or
     launcher didn't install have no status.
   - Any bundled app with a local `.bak` folder shows its revert button immediately — offline and
     before any check.
   - All network and folder-swap work runs outside the launcher's main loop in a systemd template
     unit (`nac-update@.service`, written once at startup so triggering it needs no `Reload`, with
     `KillMode=process` and `TimeoutStopSec=15`). Downloads stay in RAM (32 MiB cap), and a package
     is only installed if its SHA-256 is the one in the manifest. The unit's instance name carries
     the channel (`app-development-<id>`, `launcher-stable`; a check is just `check`). App
     packages unpack into `.stg` before stopping the app, swapping via `nac-apps`, reloading systemd
     only if the unit file changed, and restarting the app if it was running. Launcher updates
     extract `nac-launcher-setup` from the `nac-launcher-<ver>.nacb` package into
     `/run/nac-launcher/setup-<pid>-<seq>` (`create_new`) and run `install-launcher <len>` (240 s
     wait budget; the worker never kills setup, leaving it to finish if the wait expires, and maps
     its `DONE` line to a short page notice while logging details). Setup tests `--version`, swaps
     launcher and glibc, watches the restarted launcher for 45 s, and rolls back automatically on
     failure. One operation runs at a time; leaving `"App info"` does not cancel it, and the
     launcher's start queue waits only while an app folder is being exchanged (never during check,
     download, or launcher self-update).
   - In safe mode, switches keep their saved rule positions in muted colours and ignore taps while
     `"Safe mode"` appears in the footer; updates and reverts remain available. The
     bottom-right corner (`"Apps"` with a grid icon) returns to the grid, and the bottom-left
     corner stays clear for the unit's back arrow.
6. **One app per screen.** At most one `top` app runs on the top screen and at most one `window`
   app runs on the touchscreen; a `top` app and a `window` app run side by side, except while the
   `window` app has the top screen, and `task` apps count against neither screen. Tapping another
   app for the same screen stops the first one: a top-screen dashboard waits in the queue until the
   first has exited (one `WMDM` channel), while a touchscreen window app starts immediately while
   the previous one's stop (`SIGTERM`, 3 s, `SIGKILL`) finishes in the background (the launcher
   already owns the window while the grid is shown). If the new app fails to start, the first stays
   stopped. Returning to the launcher or opening a unit page stops nobody. Autostart never replaces
   an app already running on the same screen: what the driver chose stays.

What has to survive a crash of the launcher is one small file, `/run/nac-launcher/state.toml`, replaced as
a whole: the times of the last starts, safe mode, whether the `on_boot` apps had their turn, whether the
ignition was on, and the queue. An app leaves the queue when systemd has accepted its start. A crash
in between repeats at most this one start, which does no harm.

It draws when its window is new, and after that only while the page is shown and only after a change. The
compositor offers two input seats that both report each tap; it uses the first.

### How it runs an app

It writes a unit file into `/run/systemd/system`, which is in RAM, and lets systemd do the rest:

```ini
[Unit]
ConditionPathExists=!/run/prohibit_service_start

[Service]
ExecStart=/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app/van-diesel
WorkingDirectory=/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app
Environment=XDG_RUNTIME_DIR=/tmp
Environment=NAC_APP_ID=van-diesel
NotifyAccess=main
LimitCORE=1
TimeoutAbortSec=2
TimeoutStopSec=3
CPUAffinity=3
ControlGroup=cpu:/nac-apps
ControlGroupAttribute=cpu.shares 64
OOMScoreAdjust=900

# a dashboard
Type=notify
TimeoutStartSec=15
WatchdogSec=10
Restart=on-failure
RestartSec=5
StartLimitInterval=600
StartLimitBurst=5

# a task
ExecStopPost=/mnt/mmc_ovip_rw/launcher/nac-launcher --release
```

The unit has systemd 204 with the maker's changes. What matters there:

- The start limit belongs in `[Service]`. It counts every start, so the launcher resets it
  (`ResetFailedUnit`) before a start of its own.
- A hung program first gets SIGABRT, and each fatal signal starts the unit's crash reporter, which
  packs a full dump into RAM. `LimitCORE=1` is the one value with which the kernel skips it.
- `cpu:/nac-apps` is a group beside the unit's own ones, with the weight 64 where they have 1024. A
  weight inside the unit's group for services would only count against those, not against CarPlay.
- `READY=1` only means something with `Type=notify`. A dashboard is ready when its loop runs, also
  without a connection to the car.
- systemd 204 caches a missing unit if queried before its file exists, and `NeedDaemonReload` does
  not report it. At each start, the launcher writes any unit file that differs (showing an error in
  the app's row if it cannot be written, while still letting a running app be stopped), stops and
  removes any `nac-app-*` unit without a live app (only after a complete scan and only once
  `StopUnit` is accepted), and always calls `Reload` once after the unit has booted (30 s call
  timeout, retrying with growing pauses up to a fixed limit before logging and letting starts try).
  Starting an app never writes or reloads.
- The unit's kernel has neither memory limits for groups nor CPU quotas. So all apps share one of the
  four cores, and every five seconds the launcher compares each app's memory with 200 MB. An app above
  that is stopped, logged with its memory usage, and marked; it can be started again by hand.

systemd forgets a unit that has ended well, its status text included. The one text about how an app ended
therefore stands in `/run/nac-launcher/<id>.result`: a task writes how it went, also when it failed, and
the launcher why it stopped an app. It is shown while the app isn't running, and deleted before the next
start. An app that failed without a word has "crashed".

### How the unit runs the launcher

`/etc/systemd/system/ovip-pi-wb-0-0.service.d/99-launcher.conf`, the one file we add to the system
partition:

```ini
[Unit]
Requires=emmc-mount-rw.service
After=emmc-mount-rw.service

[Service]
ExecStart=
ExecStart=/mnt/mmc_ovip_rw/launcher/nac-launcher
Environment=LD_PRELOAD= XDG_RUNTIME_DIR=/tmp
NotifyAccess=main
WatchdogSec=30
LimitCORE=1
TimeoutAbortSec=2
StartLimitInterval=600
StartLimitBurst=8
```

There is no `Restart=`: the unit's browser factory already starts this service again when it ends, and
two that do so get in each other's way. The start limit ends that loop if the launcher can't run at
all. The button is grey then, and the unit is otherwise as always.

### Installing and updating

`nac-launcher-install` is a single PC program that embeds both `nac-launcher-setup` (a static ARMv7
binary copied to `/tmp` over SSH and removed on exit) and the unit bundle (`launcher/nac-launcher`,
`launcher/glibc/`, and bundled `apps/<id>/`).

- **Versions.** The launcher has the version of the workspace, and each app the one in its `app.toml`.
  Builds from `main` carry the number of commits on `main` as a fourth number (`0.1.0.57`), which the
  release workflow passes in `NAC_BUILD_NUMBER` and only the built files contain. A release, made by a
  tag, has the plain versions.
- **Bundled vs user apps.** Every bundled app folder carries a `.bundled` marker containing its own
  app id (`<id>\n`). A folder without a matching marker is treated as user-installed: `install`
  leaves it untouched with a warning if an id collides, and `uninstall` keeps it and its settings.
- **Staging and order.** `install` removes any leftover `.stage` folder before checking free space,
  streams the bundle into `/mnt/mmc_ovip_rw/launcher/.stage/` through the shared `nac_apps::nacb`
  unpacker, and verifies the full length before changing anything. Before touching any live file,
  setup runs `<stage>/launcher/nac-launcher --version` (3 s limit); because `--version` runs before
  D-Bus and Wayland, this proves the binary executes and matches the unit's architecture (no more).
  Changed `glibc/` is swapped into place and changed bundled apps are installed via `nac-apps`
  (`.stg` → `.app`, moving the previous version to `.bak`; unchanged folders are skipped). Retired
  bundled apps are stopped (`nac-app-<id>.service`) and removed in all three slot forms (`.app`,
  `.bak`, `.stg`), then `nac-launcher` is placed and the two system-partition files are updated in
  one read-write window.
- **On-car launcher updates (`install-launcher <len>`).** For self-updates from the car's screen,
  `nac-launcher-setup install-launcher <len>` accepts a launcher-only `NACB` package
  (`launcher/nac-launcher`, optional `launcher/glibc/...`, and optional `nac-launcher-setup` which
  is skipped on disk), rejects any `apps/...` entry, runs the same pre-live `--version` check,
  never touches `apps/`, `settings/`, or `/etc/windowmanager.conf`, skips `systemctl daemon-reload`
  unless `99-launcher.conf` changed, waits 45 seconds (longer than `WatchdogSec=30`) before
  deleting `.nac-launcher.prev` and `.glibc.old`, and reports progress and completion with the
  same `DETACHED` / `PROGRESS` / `WARN` / `DONE` line protocol. The launcher self-update caller
  will run `nac-update@.service` with `KillMode=process` and `TimeoutStopSec=15` (`setup` is
  protected by `KillMode=process` only as a child of the update worker); the unit's normal shutdown
  reaches `UNMOUNT_FS` in 11–14 s and powers off in 14–18 s, and setup polls
  `/run/prohibit_service_start` every 25 ms even while waiting on `systemctl` so it restores
  `.nac-launcher.prev` and `.glibc.old` on eMMC within a second. If a power cut interrupts
  confirmation, `nac-launcher` itself settles the leftovers under `/run/nac-launcher-install.lock`
  (skipping whenever setup holds the lock): after running cleanly outside safe mode for 60 seconds
  it removes `.nac-launcher.prev` and `.glibc.old` on a background thread (never on the main loop);
  if it enters safe mode while `.nac-launcher.prev` is present, it restores `.nac-launcher.prev`
  and `.glibc.old`, clears its start count, and exits so systemd starts the previous launcher.
- **Uninstall and rollback.** `uninstall` restores the system partition first, checks that the
  original browser runs, stops each bundled app service, removes `launcher/`, all bundled app
  folders (`.app`, `.bak`, `.stg`, deleting `.bundled` last so an interrupted removal is still
  recognised on retry), and their `/mnt/mmc_ovip_rw/settings/<id>.toml` files plus
  `settings/launcher.toml`; user apps and their settings stay. A failed update rolls back to the
  previous `nac-launcher` (preserving an existing `.nac-launcher.prev` across an unconfirmed power
  cut so rollback always returns to the last confirmed binary); a failed first install reverts the
  system partition and cleans up the newly placed launcher, runtime, and bundled apps without
  deleting user settings.

### When things go wrong

| What | Then |
|---|---|
| an app crashes or hangs | started again, five times in ten minutes at most; then its tile says so |
| the launcher crashes or hangs | started again; the apps run on |
| it starts for the fourth time in ten minutes | safe mode until the next boot: no autostart |
| the compositor is late or gone | the portal is answered as always; the window comes when it can |
| it starts for the ninth time in ten minutes | it stays off until the next boot |
| the bus or a service of the unit is gone | it carries on and connects again |
| the apps' folder or the switches can't be read | an empty page or the defaults, never an exit |
| the eMMC is full or read-only | everything works except saving, and the page says so |
| the firmware isn't 21.08.90.52 | the page says so, and no app starts |
| the unit shuts down (the file above, or the portal's `sgnShutDown`) | the launcher tells systemd to stop the apps and exits, within a second |
| the launcher alone is stopped (SIGTERM) | it exits, and the apps run on |
| an app holding sound crashes (`kill -9`) | the launcher sees socket EOF, disconnects source 54, and the radio returns |
| the launcher crashes while an app holds sound | the app sees socket EOF; the restarted launcher checks `GetListMainConnections` and disconnects orphan source 54 so the radio returns |
| a phone call or ringtone suspends sound | the launcher passes `SOUND PAUSED` without disconnecting and sends `SOUND PLAYING` when `AudioManager` resumes it (or disconnects if the app leaves while paused) |
| the user switches to the radio or another main source | `AudioManager` drops source 54 and the launcher sends `SOUND LOST` |
| `AudioManager` restarts or is absent | the launcher drops stale calls, sends `SOUND LOST`, stays idle without polling while no owner exists, and talks only to the new unique bus name with `NO_AUTO_START` |

## Tests

- **On the PC, in CI:** all logic, with a car and a unit in memory and a clock that the test moves.
- **On an emulated unit,** with one command on a developer's machine, as the firmware can't be in CI:
  nactwin starts a throwaway copy of a unit, and the failures above are caused for real: killed and
  frozen processes, a full disk, a power cut while saving, a car that doesn't answer or answers late,
  an ignition that changes quickly. After each, the unit's own radio page must work.
