# nac-launcher

A launcher and app framework that runs on a real Continental NAC head unit. Start with `README.md`;
the design is in `docs/design.md`.

## The bar
This runs in a car, at every start. The radio, navigation, phone and CarPlay must work as if it
weren't there, whatever goes wrong in it.
- Every wait has a time limit. The main loop never blocks.
- A missing, slow or restarting service of the unit, a broken file or a full disk never ends a
  program: it carries on without, and recovers by itself.
- A value from the car that is missing or old is unknown, never zero.
- Nothing of ours starts before the unit has finished booting.
- Times are measured with the monotonic clock: the unit sets its wall clock some time after boot.
- Settings are written so that a power cut leaves the old or the new version, never half of one.
- The system partition gets one new file, the drop-in, and two exchanged numbers in the window
  manager's settings. Everything else is on the eMMC. No regular writes
  to the NAND, and few to the eMMC: logs and state that may be lost go to RAM.
- Video plays only while the car stands with the parking brake on.

## Code
- Rust. Programs for the unit are static (`armv7-unknown-linux-musleabihf`) wherever they can be.
- Presentable: small, well-structured modules with designed interfaces; comments say why. Unsafe code
  is confined to thin, documented layers.
- The library gets a feature when an app needs it, not before.
- Each failure we handle has a test that causes it.

## Content
- Only our own work: no firmware files or contents, decompiled code, keys or personal data.
- Tracked files read as project documentation: no session-, machine- or person-specific wording or
  paths.
