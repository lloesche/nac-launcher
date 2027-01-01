//! Golden-picture tests for the `800×425` launcher pages (icon grid and `"App info"`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nac_draw::{Color, Image, Picture, TextStyle, assert_picture};
use nac_launcher::launcher::{Event, Launcher, Memory, OOM_RESULT_TEXT};
use nac_launcher::layout::APP_INFO_LAYOUT;
use nac_launcher::manifest::{AppId, AppKind, AppManifest, AppVersion};
use nac_launcher::notice;
use nac_launcher::render::draw_page;
use nac_launcher::settings::LauncherSettings;
use nac_launcher::units::{ActiveState, UnitSnapshot};
use nac_launcher::update::channel::Channel;
use nac_launcher::update::manifest::{AppPackage, LauncherPackage, UpdateManifest};
use nac_launcher::update::status::{UpdateOp, UpdatePhase, UpdateStatus};

fn golden_base(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("golden").join(name)
}

fn sample_app(
    id: &str,
    name: &str,
    version: &str,
    kind: AppKind,
    on_boot: bool,
    on_ignition: bool,
) -> AppManifest {
    AppManifest {
        id: AppId::parse(id).unwrap(),
        version: AppVersion::parse(version).unwrap(),
        name: name.to_owned(),
        icon: None,
        program: id.to_owned(),
        kind,
        on_boot,
        on_ignition,
        dir: PathBuf::from(format!("/mnt/mmc_ovip_rw/apps/{id}-{version}.app")),
    }
}

fn open_app_info(launcher: &mut Launcher) {
    // The pictures don't depend on the version that is being built.
    launcher.set_launcher_version(AppVersion::parse("0.1.0").unwrap());
    launcher.handle(Event::Visible(true), Duration::from_secs(10));
    launcher.handle(Event::TouchDown { x: 700, y: 400 }, Duration::from_secs(11));
    launcher.handle(Event::TouchUp { x: 700, y: 400 }, Duration::from_secs(11));
}

#[test]
fn empty_page_matches_reference_picture() {
    let launcher = Launcher::new(Vec::new(), LauncherSettings::default(), Memory::default(), true);
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &BTreeMap::new(), &mut picture);
    assert_picture(&picture, golden_base("empty"));
}

#[test]
fn apps_grid_matches_reference_picture() {
    let apps = vec![
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.2.0", AppKind::Task, false, true),
        sample_app("van-diesel", "Van Diesel", "0.3.1", AppKind::Top, false, false),
        sample_app("light-foot", "Light Foot", "0.1.4", AppKind::Top, false, false),
        sample_app("drive-in", "Drive-In", "0.1.0", AppKind::Top, false, false),
        sample_app("network", "Network", "0.1.0", AppKind::Task, true, false),
        sample_app("trip-book", "Trip Book", "1.0.0", AppKind::Top, true, false),
    ];
    let mut launcher = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    launcher.handle(
        Event::Unit(
            AppId::parse("start-stop-stopper").unwrap(),
            UnitSnapshot { active_state: ActiveState::Active, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    launcher.handle(
        Event::Unit(
            AppId::parse("van-diesel").unwrap(),
            UnitSnapshot { active_state: ActiveState::Activating, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    launcher.handle(
        Event::Unit(
            AppId::parse("network").unwrap(),
            UnitSnapshot { active_state: ActiveState::Inactive, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    launcher.handle(
        Event::Results(BTreeMap::from([(
            AppId::parse("network").unwrap(),
            OOM_RESULT_TEXT.to_owned(),
        )])),
        Duration::from_secs(10),
    );

    let icons = sample_icons();
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("apps"));
}

#[test]
fn safe_mode_page_matches_reference_picture() {
    let apps = vec![
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.2.0", AppKind::Task, false, true),
        sample_app("van-diesel", "Van Diesel", "0.3.1", AppKind::Top, false, false),
        sample_app("trip-meter", "Trip Meter", "1.0.0", AppKind::Task, true, true),
    ];
    let settings = LauncherSettings {
        on_boot: BTreeMap::from([(AppId::parse("trip-meter").unwrap(), true)]),
        on_ignition: BTreeMap::from([
            (AppId::parse("start-stop-stopper").unwrap(), true),
            (AppId::parse("trip-meter").unwrap(), true),
        ]),
        ..LauncherSettings::default()
    };
    let safe_mem = Memory { safe_mode: true, ..Memory::default() };
    let mut safe = Launcher::new(apps, settings, safe_mem, true);
    open_app_info(&mut safe);
    let mut picture = Picture::new();
    draw_page(&safe.page(), &sample_icons(), &mut picture);
    assert_picture(&picture, golden_base("safe"));
}

#[test]
fn app_info_page_matches_reference_picture() {
    let apps = vec![
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.2.0", AppKind::Task, false, true),
        sample_app("trip-meter", "Trip Meter", "1.0.0", AppKind::Task, true, true),
        sample_app("van-diesel", "Van Diesel", "0.3.1", AppKind::Top, false, false),
        sample_app("light-foot", "Light Foot", "0.1.4", AppKind::Top, false, false),
    ];
    let settings = LauncherSettings {
        on_boot: BTreeMap::from([(AppId::parse("trip-meter").unwrap(), true)]),
        on_ignition: BTreeMap::from([(AppId::parse("start-stop-stopper").unwrap(), true)]),
        ..LauncherSettings::default()
    };
    let mut launcher = Launcher::new(apps, settings, Memory::default(), true);
    open_app_info(&mut launcher);
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &sample_icons(), &mut picture);
    assert_picture(&picture, golden_base("app-info"));
}

#[test]
fn scrolled_grid_with_icons_matches_reference_picture() {
    let apps: Vec<AppManifest> = (0..9)
        .map(|i| {
            let id = format!("app-{i:02}");
            let name = format!("App {i:02}");
            sample_app(&id, &name, "0.1.0", AppKind::Top, i % 2 == 0, i % 3 != 0)
        })
        .collect();

    let mut launcher = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    launcher.handle(Event::Visible(true), Duration::from_secs(10));
    launcher.handle(
        Event::Unit(
            AppId::parse("app-03").unwrap(),
            UnitSnapshot { active_state: ActiveState::Deactivating, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    launcher.handle(
        Event::Unit(
            AppId::parse("app-07").unwrap(),
            UnitSnapshot { active_state: ActiveState::Active, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    // Scroll down one full grid row (160 px) so items 4-9 of 9 are visible.
    launcher.handle(Event::TouchDown { x: 300, y: 280 }, Duration::from_secs(11));
    launcher.handle(Event::TouchMove { x: 300, y: 120 }, Duration::from_secs(11));
    launcher.handle(Event::TouchUp { x: 300, y: 120 }, Duration::from_secs(11));
    let icons = BTreeMap::from([
        (AppId::parse("app-03").unwrap(), synthetic_icon([0x1E, 0x3A, 0x5F], [0x4E, 0xC9, 0xB0])),
        (AppId::parse("app-04").unwrap(), synthetic_icon([0x3B, 0x26, 0x48], [0xF0, 0xA8, 0x48])),
        (AppId::parse("app-05").unwrap(), synthetic_icon([0x1C, 0x46, 0x34], [0x88, 0xE0, 0x6A])),
        (AppId::parse("app-06").unwrap(), synthetic_icon([0x4A, 0x2A, 0x22], [0xE8, 0x6B, 0x5B])),
    ]);
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("scrolled"));
}

#[test]
fn site_grid_matches_reference_picture() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let apps = vec![
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.1.0", AppKind::Task, false, true),
        sample_app("van-diesel", "Van Diesel", "0.1.0", AppKind::Top, false, false),
        sample_app("light-foot", "Light Foot", "0.1.0", AppKind::Top, false, false),
    ];
    let mut launcher = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    launcher.handle(
        Event::Unit(
            AppId::parse("start-stop-stopper").unwrap(),
            UnitSnapshot { active_state: ActiveState::Active, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    let load_icon = |dir: &str| {
        let bytes = std::fs::read(workspace.join("apps").join(dir).join("icon.png")).unwrap();
        Image::from_png(&bytes).unwrap()
    };
    let icons = BTreeMap::from([
        (AppId::parse("start-stop-stopper").unwrap(), load_icon("start-stop-stopper")),
        (AppId::parse("van-diesel").unwrap(), load_icon("van-diesel")),
        (AppId::parse("light-foot").unwrap(), load_icon("light-foot")),
    ]);
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &icons, &mut picture);
    assert_picture(&picture, workspace.join("site").join("img").join("launcher-grid"));
}

/// A release with the launcher and the `apps` (`id`, name, version) in it.
fn release(launcher: &str, apps: &[(&str, &str, &str)]) -> UpdateManifest {
    let version = |v: &str| AppVersion::parse(v).unwrap();
    let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    UpdateManifest {
        release: "latest".to_owned(),
        launcher: LauncherPackage {
            version: version(launcher),
            file: format!("nac-launcher-{launcher}.nacb"),
            sha256: sha256.clone(),
        },
        apps: apps
            .iter()
            .map(|&(id, name, v)| AppPackage {
                id: AppId::parse(id).unwrap(),
                name: name.to_owned(),
                version: version(v),
                file: format!("{id}-{v}.nacb"),
                sha256: sha256.clone(),
            })
            .collect(),
    }
}

/// The state that the mock-ups of `10-release-channel` show: Start/Stop Stopper runs and follows
/// development, all else is stable, and three apps aren't installed.
fn channel_launcher(both_switches: bool) -> Launcher {
    let stopper = AppId::parse("start-stop-stopper").unwrap();
    let apps = vec![sample_app(
        "start-stop-stopper",
        "Start/Stop Stopper",
        "0.1.0.57",
        AppKind::Task,
        both_switches,
        true,
    )];
    let settings = LauncherSettings {
        on_ignition: BTreeMap::from([(stopper.clone(), true)]),
        channels: BTreeMap::from([(stopper.clone(), Channel::Development)]),
        ..LauncherSettings::default()
    };
    let mut launcher = Launcher::new(apps, settings, Memory::default(), true);
    launcher.set_update_inventory(
        BTreeMap::from([(stopper.clone(), AppVersion::parse("0.1.0.56").unwrap())]),
        BTreeSet::from([stopper.clone()]),
    );
    let apps = |v| {
        [
            ("drive-in", "Drive-in", v),
            ("light-foot", "Light Foot", v),
            ("start-stop-stopper", "Start/Stop Stopper", v),
            ("van-diesel", "Van Diesel", v),
        ]
    };
    let manifests = BTreeMap::from([
        (Channel::Stable, release("0.1.0", &apps("0.1.0"))),
        (Channel::Development, release("0.1.0.58", &apps("0.1.0.58"))),
    ]);
    launcher.handle(Event::UpdateManifestsLoaded(manifests), Duration::from_secs(10));
    set_unit(&mut launcher, "start-stop-stopper", ActiveState::Active);
    open_app_info(&mut launcher);
    launcher
}

fn set_unit(launcher: &mut Launcher, id: &str, state: ActiveState) {
    launcher.handle(
        Event::Unit(
            AppId::parse(id).unwrap(),
            UnitSnapshot { active_state: state, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
}

fn tap(launcher: &mut Launcher, x: i32, y: i32) {
    launcher.handle(Event::TouchDown { x, y }, Duration::from_secs(12));
    launcher.handle(Event::TouchUp { x, y }, Duration::from_secs(12));
}

fn assert_page(launcher: &Launcher, golden: &str) {
    let mut picture = Picture::new();
    draw_page(&launcher.page(), &sample_icons(), &mut picture);
    assert_picture(&picture, golden_base(golden));
}

#[test]
fn release_channels_match_the_mockups() {
    assert_page(&channel_launcher(false), "channels-closed");
    assert_page(&channel_launcher(true), "channels-both");

    let mut open = channel_launcher(false);
    tap(&mut open, 500, 111);
    assert_page(&open, "channels-open");

    let mut bottom = channel_launcher(false);
    tap(&mut bottom, 500, 315);
    assert_page(&bottom, "channels-bottom");

    let mut updating = channel_launcher(false);
    updating.handle(
        Event::UpdatePoll {
            active: true,
            status: Some(UpdateStatus {
                op: UpdateOp::App {
                    id: AppId::parse("start-stop-stopper").unwrap(),
                    channel: Channel::Development,
                },
                phase: UpdatePhase::Downloading,
                percent: Some(40),
                message: String::new(),
            }),
        },
        Duration::from_secs(13),
    );
    assert_page(&updating, "channels-updating");
}

#[test]
fn failed_check_and_stop_states_match_reference_pictures() {
    // A failed check says so in the place of the row count; the local way back stays.
    let mut offline = channel_launcher(false);
    offline.handle(Event::UpdateManifestsLoaded(BTreeMap::new()), Duration::from_secs(12));
    offline.handle(
        Event::UpdatePoll {
            active: false,
            status: Some(UpdateStatus {
                op: UpdateOp::Check,
                phase: UpdatePhase::Error,
                percent: None,
                message: "Server not reached".to_owned(),
            }),
        },
        Duration::from_secs(12),
    );
    set_unit(&mut offline, "start-stop-stopper", ActiveState::Inactive);
    assert_page(&offline, "app-info-offline");

    // "Stopping…" in both widths, and "Stop" in a row without switches.
    let apps = vec![
        sample_app("drive-in", "Drive-in", "0.1.0", AppKind::Window, false, false),
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.1.0", AppKind::Task, false, true),
        sample_app("trip-meter", "Trip Meter", "0.1.0", AppKind::Task, true, true),
    ];
    let mut stopping = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    set_unit(&mut stopping, "drive-in", ActiveState::Active);
    set_unit(&mut stopping, "start-stop-stopper", ActiveState::Deactivating);
    set_unit(&mut stopping, "trip-meter", ActiveState::Deactivating);
    open_app_info(&mut stopping);
    stopping.handle(Event::TouchDown { x: 400, y: 320 }, Duration::from_secs(12));
    stopping.handle(Event::TouchMove { x: 400, y: 218 }, Duration::from_secs(12));
    stopping.handle(Event::TouchUp { x: 400, y: 218 }, Duration::from_secs(12));
    assert_page(&stopping, "app-info-stopping");
}

#[test]
fn notices_fit_in_the_place_of_the_row_count() {
    let style = TextStyle::new(APP_INFO_LAYOUT.notice_font_size, Color::rgb(0));
    let version = AppVersion::parse("0.1.0.1234").unwrap();
    let with_values = [
        notice::updated_to(version),
        notice::reverted_to(version),
        notice::server_error(503),
        notice::no_build_yet(Channel::Stable),
        notice::no_build_yet(Channel::Development),
    ];
    for text in notice::ALL.iter().copied().chain(with_values.iter().map(String::as_str)) {
        let width = style.width(text);
        assert!(width <= APP_INFO_LAYOUT.notice_max_width as f32, "{text}: {width}");
    }
}

fn sample_icons() -> BTreeMap<AppId, Image> {
    BTreeMap::from([
        (
            AppId::parse("start-stop-stopper").unwrap(),
            synthetic_icon([0x1E, 0x3A, 0x5F], [0x4E, 0xC9, 0xB0]),
        ),
        (
            AppId::parse("van-diesel").unwrap(),
            synthetic_icon([0x3B, 0x26, 0x48], [0xF0, 0xA8, 0x48]),
        ),
        (
            AppId::parse("light-foot").unwrap(),
            synthetic_icon([0x1C, 0x46, 0x34], [0x88, 0xE0, 0x6A]),
        ),
        (
            AppId::parse("trip-meter").unwrap(),
            synthetic_icon([0x4A, 0x2A, 0x22], [0xE8, 0x6B, 0x5B]),
        ),
    ])
}

fn synthetic_icon(bg: [u8; 3], badge: [u8; 3]) -> Image {
    const W: u32 = 48;
    const H: u32 = 48;
    let mut raw = Vec::with_capacity((H * (1 + W * 4)) as usize);
    for y in 0..H {
        raw.push(0); // filter: None
        for x in 0..W {
            let dx = x as i32 - 24;
            let dy = y as i32 - 24;
            let inside_badge = dx * dx + dy * dy <= 12 * 12;
            let rgb = if inside_badge { badge } else { bg };
            raw.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 0xFF]);
        }
    }
    let png = encode_uncompressed_rgba_png(W, H, &raw);
    Image::from_png(&png).unwrap()
}

fn encode_uncompressed_rgba_png(w: u32, h: u32, raw_scanlines: &[u8]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }
    fn adler32(data: &[u8]) -> u32 {
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in data {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    }
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut png, b"IHDR", &ihdr);

    let mut zlib = vec![0x78, 0x01]; // zlib header, no compression
    let mut pos = 0;
    while pos < raw_scanlines.len() {
        let end = (pos + 65535).min(raw_scanlines.len());
        let last = u8::from(end == raw_scanlines.len());
        let len = (end - pos) as u16;
        zlib.push(last);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw_scanlines[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler32(raw_scanlines).to_be_bytes());
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    png
}
