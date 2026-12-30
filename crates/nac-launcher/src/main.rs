//! `nac-launcher` binary: replaces the head unit's browser, answers the portal, draws the
//! launcher page over Wayland `wl_shm`, and runs apps through systemd.
//!
//! Invoked with `--release` by systemd's `ExecStopPost` for `kind = "task"` units to ensure no
//! car switch button is ever left pressed, and with `--allow-outgoing` by `nac-firewall.service`
//! to allow outgoing IPv4 connections once the unit has booted.

use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("nac-launcher {}", env!("NAC_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--release") => {
            if let Err(err) = nac_app::runtime::release_all_buttons() {
                nac_app::runtime::log(format_args!("nac-launcher: --release failed: {err}"));
            }
            return ExitCode::SUCCESS;
        }
        Some(nac_launcher::firewall::ALLOW_OUTGOING_FLAG) => {
            #[cfg(unix)]
            if let Err(err) = nac_launcher::firewall::allow_outgoing() {
                nac_app::runtime::log(format_args!(
                    "nac-launcher: {} failed: {err}",
                    nac_launcher::firewall::ALLOW_OUTGOING_FLAG
                ));
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    nac_apps::recover_interrupted_glibc(std::path::Path::new("/mnt/mmc_ovip_rw/launcher"));

    #[cfg(unix)]
    {
        unix_main::run()
    }
    #[cfg(not(unix))]
    {
        nac_app::runtime::log(format_args!("nac-launcher runs on the Linux head unit"));
        ExitCode::SUCCESS
    }
}

#[cfg(unix)]
mod unix_main {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use nac_app::Store;
    use nac_app::runtime::handover::unix::HandoverServer;
    use nac_app::runtime::handover::{SurfaceCmd, WINDOW_SOCK_PATH};
    use nac_app::runtime::wayland::unix::Window;
    use nac_app::runtime::wayland::{SingleTouch, Touch};
    use nac_app::runtime::{Ignition, Shutdown, Systemd, log, poll, write_atomic};
    use nac_draw::{CpuRenderer, Image, Picture};
    use nac_launcher::dbus::unix::{BusClient, read_all_results};
    use nac_launcher::launcher::{Action, Event, Launcher, Memory};
    use nac_launcher::layout::LAYOUT;
    use nac_launcher::manifest::{AppId, AppManifest, load_checked_icon_png, scan_apps};
    use nac_launcher::portal::PAGE_WINDOW_PATH;
    use nac_launcher::render::draw_page;
    use nac_launcher::settings::LauncherSettings;
    use nac_launcher::units::{
        DEFAULT_LAUNCHER_BIN, OS_RELEASE_PATH, RUNTIME_DIR, SYSTEMD_RUN_DIR, check_firmware,
        orphan_unit_ids, parse_uptime_secs, remove_unit_file, sync_unit_files, write_result,
    };

    const APPS_DIR: &str = "/mnt/mmc_ovip_rw/apps";
    /// Longest sleep when idle so `/run/prohibit_service_start` is noticed within 500 ms.
    const MAX_IDLE_SLEEP: Duration = Duration::from_millis(500);
    const SHUTDOWN_FLUSH_LIMIT: Duration = Duration::from_millis(500);

    struct Shell<'a> {
        bus: &'a mut BusClient,
        settings_store: &'a mut Store<LauncherSettings>,
        window: &'a mut Window,
        handover: &'a mut HandoverServer,
        state_path: &'a Path,
        runtime_dir: &'a Path,
    }

    fn apply_surface_cmd(window: &mut Window, cmd: SurfaceCmd) {
        match cmd {
            SurfaceCmd::Release => window.set_active(false),
            SurfaceCmd::Acquire => window.set_active(true),
            SurfaceCmd::Reregister => window.reregister(),
        }
    }

    impl Shell<'_> {
        fn stop_hung_windows(
            &mut self,
            launcher: &mut Launcher,
            to_stop: Vec<String>,
            now: Instant,
            uptime: Duration,
        ) -> bool {
            let mut should_exit = false;
            for id in to_stop {
                if let Ok(app_id) = AppId::parse(&id) {
                    should_exit |=
                        self.dispatch(launcher, Event::StopHungWindow(app_id), now, uptime);
                }
            }
            should_exit
        }
        /// Feeds one event into `launcher` and executes all resulting actions before the caller
        /// pops the next event (so e.g. `Start(b)` drops any buffered stale `Unit(b)` in `bus`).
        fn dispatch(
            &mut self,
            launcher: &mut Launcher,
            event: Event,
            now: Instant,
            uptime: Duration,
        ) -> bool {
            let mut should_exit = false;
            let mut pending = launcher.handle(event, uptime);
            for _ in 0..16 {
                if pending.is_empty() {
                    break;
                }
                let mut follow_up = Vec::new();
                for act in pending {
                    match act {
                        Action::Start(id) => {
                            if let Some(refused) =
                                self.bus.start_app(&id, self.runtime_dir, now).failed_refused()
                            {
                                follow_up.extend(
                                    launcher.handle(Event::StartFailed { id, refused }, uptime),
                                );
                            }
                        }
                        Action::Stop(id) => self.bus.stop_app(&id, now),
                        Action::StopWithReason { id, reason, rss_bytes } => {
                            if let Some(rss) = rss_bytes {
                                log(format_args!(
                                    "nac-launcher: stopping {id}: used {} MiB (limit {} MiB)",
                                    rss.div_ceil(1024 * 1024),
                                    nac_launcher::units::MEMORY_LIMIT_BYTES / (1024 * 1024)
                                ));
                            }
                            let _ = write_result(self.runtime_dir, &id, &reason);
                            self.bus.stop_app(&id, now);
                        }
                        Action::SaveMemory => save_memory(self.state_path, launcher.memory()),
                        Action::SaveSwitches => {
                            let updated = launcher.settings().clone();
                            self.settings_store.change(|s| *s = updated);
                        }
                        Action::QueryNodeState => self.bus.query_node_state(now),
                        Action::ReloadSystemd => self.bus.reload_systemd(now),
                        Action::ReloadGaveUp => {
                            log(format_args!(
                                "nac-launcher: systemd Reload failed repeatedly; continuing without reload"
                            ));
                        }
                        Action::AllowOutgoing => {
                            if let Some(refused) = self.bus.start_firewall(now).failed_refused() {
                                follow_up.extend(
                                    launcher.handle(Event::OutgoingFailed { refused }, uptime),
                                );
                            }
                        }
                        Action::ShowWindow(id) => {
                            let to_stop =
                                self.handover.request_show(id.to_string(), now, &mut |cmd| {
                                    apply_surface_cmd(self.window, cmd)
                                });
                            for hung in to_stop {
                                if let Ok(app_id) = AppId::parse(&hung) {
                                    follow_up.extend(
                                        launcher.handle(Event::StopHungWindow(app_id), uptime),
                                    );
                                }
                            }
                        }
                        Action::Exit => should_exit = true,
                    }
                }
                pending = follow_up;
            }
            should_exit
        }
    }

    pub fn run() -> ExitCode {
        let shutdown = Shutdown::install();
        if shutdown.prohibit_exists() {
            return ExitCode::SUCCESS;
        }

        let start_instant = Instant::now();
        let boot_offset = read_uptime_duration();

        // Claim conn.brw.Browser1000000 before anything else so WebBrowserFactory watches us.
        let mut bus = BusClient::connect_now(start_instant);
        let claim_deadline = start_instant + Duration::from_secs(2);
        while !bus.is_name_owned() && Instant::now() < claim_deadline {
            bus.drive(Instant::now());
            if bus.is_name_taken() {
                return ExitCode::SUCCESS;
            }
            if let Some(fd) = bus.poll_fd() {
                poll(&[fd], Duration::from_millis(20));
            } else {
                break;
            }
        }

        // Count this start BEFORE creating the window or drawing the first picture.
        let runtime_dir = PathBuf::from(RUNTIME_DIR);
        let state_path = runtime_dir.join("state.toml");
        let memory = load_memory(&state_path);

        let scan = scan_apps(Path::new(APPS_DIR));
        let apps = scan.apps;
        let icons = load_icons(&apps);
        let launcher_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_else(|| DEFAULT_LAUNCHER_BIN.to_owned());
        let systemd_dir = PathBuf::from(SYSTEMD_RUN_DIR);
        let unit_errors = sync_unit_files(&systemd_dir, &apps, &launcher_bin);
        if let Err(err) =
            nac_launcher::firewall::write_firewall_unit_file(&systemd_dir, &launcher_bin)
        {
            log(format_args!(
                "nac-launcher: write {} failed: {err}",
                nac_launcher::firewall::FIREWALL_UNIT_NAME
            ));
        }
        // Only treat missing apps as orphans if the apps scan was complete (lock held, no read
        // errors, no skipped folders); delete unit files only after systemd accepts StopUnit.
        let mut orphan_units =
            if scan.complete { orphan_unit_ids(&systemd_dir, &apps) } else { Vec::new() };

        let settings_path = Path::new(nac_app::runtime::SETTINGS_DIR).join("launcher.toml");
        let mut settings_store: Store<LauncherSettings> = Store::open_path(settings_path);
        let firmware_ok = check_firmware(Path::new(OS_RELEASE_PATH));

        let mut launcher = Launcher::new(apps, settings_store.get().clone(), memory, firmware_ok);
        launcher.set_unit_errors(unit_errors);
        let uptime_now = boot_offset + start_instant.elapsed();
        for act in launcher.record_start(uptime_now) {
            if matches!(act, Action::SaveMemory) {
                save_memory(&state_path, launcher.memory());
            }
        }

        let mut window = Window::new(PAGE_WINDOW_PATH, LAYOUT.width, LAYOUT.height);
        let mut handover = HandoverServer::bind(WINDOW_SOCK_PATH);
        let mut ignition = Ignition::new(Instant::now());
        let mut systemd = Systemd::from_env();
        let mut renderer = CpuRenderer::new();
        let mut picture = Picture::new();
        let mut last_picture = Picture::new();
        let mut have_drawn = false;

        let mut last_unit_poll: Option<Instant> = None;
        let mut last_ignition: Option<bool> = None;
        let mut last_store_failed = false;
        let mut touch = SingleTouch::default();

        loop {
            let now = Instant::now();
            let uptime = boot_offset + now.saturating_duration_since(start_instant);
            let mut should_exit = false;

            {
                let mut shell = Shell {
                    bus: &mut bus,
                    settings_store: &mut settings_store,
                    window: &mut window,
                    handover: &mut handover,
                    state_path: &state_path,
                    runtime_dir: &runtime_dir,
                };

                if shutdown.prohibit_exists() {
                    should_exit |= shell.dispatch(&mut launcher, Event::Shutdown, now, uptime);
                } else if shutdown.sigterm_received() {
                    shutdown.drain_wake();
                    should_exit |= shell.dispatch(&mut launcher, Event::Sigterm, now, uptime);
                }

                // Drive bus and process ONE launcher::Event at a time so actions run immediately.
                shell.bus.drive(now);
                if shell.bus.is_name_taken() {
                    return ExitCode::SUCCESS;
                }
                if shell.bus.is_ready() && !orphan_units.is_empty() {
                    let pending = std::mem::take(&mut orphan_units);
                    for id in pending {
                        if !shell.bus.stop_orphan(&id, now) {
                            orphan_units.push(id);
                        }
                    }
                }
                while let Some(id) = shell.bus.pop_stopped_orphan() {
                    remove_unit_file(&systemd_dir, &id);
                }
                let mut saw_unit = false;
                while let Some(ev) = shell.bus.pop_event() {
                    if matches!(ev, Event::Unit(_, _)) {
                        saw_unit = true;
                    }
                    if let Event::Visible(v) = ev {
                        let to_stop = shell
                            .handover
                            .on_visible(v, &mut |cmd| apply_surface_cmd(shell.window, cmd));
                        should_exit |= shell.stop_hung_windows(&mut launcher, to_stop, now, uptime);
                    }
                    should_exit |= shell.dispatch(&mut launcher, ev, now, uptime);
                }
                let to_stop =
                    shell.handover.step(now, &mut |cmd| apply_surface_cmd(shell.window, cmd));
                should_exit |= shell.stop_hung_windows(&mut launcher, to_stop, now, uptime);
                if saw_unit {
                    let results = read_all_results(&runtime_dir, launcher.apps());
                    should_exit |=
                        shell.dispatch(&mut launcher, Event::Results(results), now, uptime);
                }

                for tev in shell.window.step(now) {
                    if let Some(t) = touch.feed(tev) {
                        if matches!(t, Touch::Down { .. }) && !launcher.is_visible() {
                            let to_stop = shell
                                .handover
                                .on_visible(true, &mut |cmd| apply_surface_cmd(shell.window, cmd));
                            should_exit |=
                                shell.stop_hung_windows(&mut launcher, to_stop, now, uptime);
                        }
                        let ev = match t {
                            Touch::Down { x, y } => Event::TouchDown { x, y },
                            Touch::Move { x, y } => Event::TouchMove { x, y },
                            Touch::Up { x, y } => Event::TouchUp { x, y },
                            Touch::Cancel => Event::TouchCancel,
                        };
                        should_exit |= shell.dispatch(&mut launcher, ev, now, uptime);
                    }
                }

                ignition.step(now);
                let cur_ign = ignition.state();
                if cur_ign != last_ignition {
                    last_ignition = cur_ign;
                    should_exit |=
                        shell.dispatch(&mut launcher, Event::Ignition(cur_ign), now, uptime);
                }

                let cur_failed = shell.settings_store.failed();
                if cur_failed != last_store_failed {
                    last_store_failed = cur_failed;
                    should_exit |=
                        shell.dispatch(&mut launcher, Event::StoreFailed(cur_failed), now, uptime);
                }

                should_exit |= shell.dispatch(&mut launcher, Event::Tick, now, uptime);

                let poll_iv = launcher.unit_poll_interval();
                if shell.bus.is_ready()
                    && last_unit_poll.is_none_or(|t| now.saturating_duration_since(t) >= poll_iv)
                {
                    last_unit_poll = Some(now);
                    shell.bus.poll_units(launcher.apps(), now);
                    let results = read_all_results(&runtime_dir, launcher.apps());
                    should_exit |=
                        shell.dispatch(&mut launcher, Event::Results(results), now, uptime);
                }
            }

            if should_exit {
                let flush_deadline = Instant::now() + SHUTDOWN_FLUSH_LIMIT;
                while let Some((fd, true)) = bus.poll_fd() {
                    let now = Instant::now();
                    if now >= flush_deadline {
                        break;
                    }
                    bus.drive(now);
                    if bus.poll_fd().is_some_and(|(_, w)| w) {
                        let rem = flush_deadline.saturating_duration_since(Instant::now());
                        poll(&[(fd, true)], rem.min(Duration::from_millis(20)));
                    }
                }
                systemd.stopping();
                return ExitCode::SUCCESS;
            }

            if window.can_draw() && (window.needs_first_frame() || launcher.is_visible()) {
                draw_page(&launcher.page(), &icons, &mut picture);
                if (!have_drawn || window.needs_first_frame() || picture != last_picture)
                    && window.present_picture(&mut renderer, &picture, now)
                {
                    std::mem::swap(&mut last_picture, &mut picture);
                    have_drawn = true;
                }
            }

            systemd.watchdog(now);

            let mut fds = Vec::with_capacity(6);
            if let Some(fd) = bus.poll_fd() {
                fds.push(fd);
            }
            if let Some(fd) = window.fd() {
                fds.push((fd, false));
            }
            handover.poll_fds(&mut fds);
            if let Some(fd) = ignition.poll_fd() {
                fds.push(fd);
            }
            if let Some(fd) = shutdown.wake_fd() {
                fds.push((fd, false));
            }

            let now = Instant::now();
            let mut wait = MAX_IDLE_SLEEP;
            if let Some(last) = last_unit_poll {
                let next_poll = last + launcher.unit_poll_interval();
                wait = wait.min(next_poll.saturating_duration_since(now));
            }
            for dl in [bus.next_deadline(), ignition.next_deadline(), handover.next_deadline()]
                .into_iter()
                .flatten()
            {
                wait = wait.min(dl.saturating_duration_since(now));
            }
            poll(&fds, wait.max(Duration::from_millis(1)));
        }
    }

    fn read_uptime_duration() -> Duration {
        fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| parse_uptime_secs(&s))
            .map(Duration::from_secs)
            .unwrap_or_default()
    }

    fn load_memory(path: &Path) -> Memory {
        let Ok(text) = fs::read_to_string(path) else {
            return Memory::default();
        };
        toml::from_str(&text).unwrap_or_default()
    }

    fn save_memory(path: &Path, memory: &Memory) {
        if let Ok(text) = toml::to_string_pretty(memory) {
            let _ = write_atomic(path, text.as_bytes(), false);
        }
    }

    fn load_icons(apps: &[AppManifest]) -> BTreeMap<AppId, Image> {
        let mut map = BTreeMap::new();
        for app in apps {
            let Some(path) = app.icon_path() else {
                continue;
            };
            match load_checked_icon_png(&path).and_then(|bytes| {
                Image::from_png(&bytes).map_err(|e| format!("decode failed: {e}"))
            }) {
                Ok(img) => {
                    map.insert(app.id.clone(), img);
                }
                Err(err) => {
                    log(format_args!("nac-launcher: icon {} skipped: {err}", path.display()));
                }
            }
        }
        map
    }
}
