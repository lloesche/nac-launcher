//! Golden-picture tests for the `800×425` launcher pages (icon grid and `"App info"`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nac_draw::{Image, Picture, assert_picture};
use nac_launcher::launcher::{Event, Launcher, Memory, OOM_RESULT_TEXT};
use nac_launcher::manifest::{AppId, AppKind, AppManifest, AppVersion};
use nac_launcher::render::draw_page;
use nac_launcher::settings::LauncherSettings;
use nac_launcher::units::{ActiveState, UnitSnapshot};
use nac_launcher::update::manifest::{
    AppPackage, LauncherPackage, MANIFEST_SCHEMA, UpdateManifest,
};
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

fn sample_update_manifest() -> UpdateManifest {
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    UpdateManifest {
        schema: MANIFEST_SCHEMA,
        release: AppVersion::parse("0.2.0").unwrap(),
        launcher: LauncherPackage {
            version: AppVersion::parse("0.2.0").unwrap(),
            file: "nac-launcher-0.2.0.nacb".to_owned(),
            size: 1_000_000,
            sha256: hash.clone(),
        },
        apps: vec![
            AppPackage {
                id: AppId::parse("van-diesel").unwrap(),
                name: "Van Diesel".to_owned(),
                version: AppVersion::parse("0.2.0").unwrap(),
                file: "van-diesel-0.2.0.nacb".to_owned(),
                size: 500_000,
                sha256: hash.clone(),
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
            AppPackage {
                id: AppId::parse("light-foot").unwrap(),
                name: "Light Foot".to_owned(),
                version: AppVersion::parse("0.2.0").unwrap(),
                file: "light-foot-0.2.0.nacb".to_owned(),
                size: 500_000,
                sha256: hash.clone(),
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
            AppPackage {
                id: AppId::parse("road-notes").unwrap(),
                name: "Road Notes".to_owned(),
                version: AppVersion::parse("0.1.0").unwrap(),
                file: "road-notes-0.1.0.nacb".to_owned(),
                size: 400_000,
                sha256: hash,
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
        ],
    }
}

fn update_test_launcher() -> Launcher {
    let apps = vec![
        sample_app("van-diesel", "Van Diesel", "0.2.0", AppKind::Top, false, false),
        sample_app("light-foot", "Light Foot", "0.1.0", AppKind::Top, false, false),
        sample_app("custom-app", "Custom App", "2.3.1", AppKind::Task, true, false),
    ];
    let mut launcher = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    launcher.set_launcher_version(AppVersion::parse("0.1.0").unwrap());
    launcher.set_update_inventory(
        BTreeMap::from([(
            AppId::parse("van-diesel").unwrap(),
            AppVersion::parse("0.1.0").unwrap(),
        )]),
        BTreeSet::from([AppId::parse("van-diesel").unwrap(), AppId::parse("light-foot").unwrap()]),
    );
    open_app_info(&mut launcher);
    launcher
}

#[test]
fn app_info_update_states_match_reference_pictures() {
    let icons = sample_icons();
    let mut picture = Picture::new();

    // 1. Checked manifest with available updates, Up to date + Revert, and Install row.
    let mut available = update_test_launcher();
    available.handle(
        Event::UpdateManifestLoaded(Some(sample_update_manifest())),
        Duration::from_secs(12),
    );
    draw_page(&available.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-available"));

    // 2. Active download progress bar on Light Foot (40%).
    let mut updating = update_test_launcher();
    updating.handle(
        Event::UpdateManifestLoaded(Some(sample_update_manifest())),
        Duration::from_secs(12),
    );
    updating.handle(
        Event::UpdatePoll {
            active: true,
            status: Some(UpdateStatus {
                op: UpdateOp::App(AppId::parse("light-foot").unwrap()),
                phase: UpdatePhase::Downloading,
                percent: Some(40),
                message: String::new(),
            }),
        },
        Duration::from_secs(13),
    );
    draw_page(&updating.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-update"));

    // 3. Offline check failure banner in footer with local Revert still active.
    let mut offline = update_test_launcher();
    offline.handle(
        Event::UpdatePoll {
            active: false,
            status: Some(UpdateStatus {
                op: UpdateOp::Check,
                phase: UpdatePhase::Error,
                percent: None,
                message: "Could not reach update server.".to_owned(),
            }),
        },
        Duration::from_secs(12),
    );
    draw_page(&offline.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-offline"));
}

fn stop_test_launcher(stopper_state: ActiveState) -> Launcher {
    let apps = vec![
        sample_app("van-diesel", "Van Diesel", "0.1.0", AppKind::Top, false, false),
        sample_app("light-foot", "Light Foot", "0.1.0", AppKind::Top, false, false),
        sample_app("drive-in", "Drive-in", "0.1.0", AppKind::Window, false, false),
        sample_app("start-stop-stopper", "Start/Stop Stopper", "0.1.0", AppKind::Task, true, true),
    ];
    let settings = LauncherSettings {
        on_ignition: BTreeMap::from([(AppId::parse("start-stop-stopper").unwrap(), true)]),
        ..LauncherSettings::default()
    };
    let mut launcher = Launcher::new(apps, settings, Memory::default(), true);
    launcher.set_launcher_version(AppVersion::parse("0.1.0").unwrap());
    launcher.set_update_inventory(
        BTreeMap::from([(
            AppId::parse("start-stop-stopper").unwrap(),
            AppVersion::parse("0.0.9").unwrap(),
        )]),
        BTreeSet::from([
            AppId::parse("van-diesel").unwrap(),
            AppId::parse("light-foot").unwrap(),
            AppId::parse("drive-in").unwrap(),
            AppId::parse("start-stop-stopper").unwrap(),
        ]),
    );
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    let manifest = UpdateManifest {
        schema: MANIFEST_SCHEMA,
        release: AppVersion::parse("0.2.0").unwrap(),
        launcher: LauncherPackage {
            version: AppVersion::parse("0.1.0").unwrap(),
            file: "nac-launcher-0.1.0.nacb".to_owned(),
            size: 1_000_000,
            sha256: hash.clone(),
        },
        apps: vec![
            AppPackage {
                id: AppId::parse("light-foot").unwrap(),
                name: "Light Foot".to_owned(),
                version: AppVersion::parse("0.2.0").unwrap(),
                file: "light-foot-0.2.0.nacb".to_owned(),
                size: 500_000,
                sha256: hash.clone(),
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
            AppPackage {
                id: AppId::parse("drive-in").unwrap(),
                name: "Drive-in".to_owned(),
                version: AppVersion::parse("0.1.0").unwrap(),
                file: "drive-in-0.1.0.nacb".to_owned(),
                size: 500_000,
                sha256: hash.clone(),
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
            AppPackage {
                id: AppId::parse("start-stop-stopper").unwrap(),
                name: "Start/Stop Stopper".to_owned(),
                version: AppVersion::parse("0.2.0").unwrap(),
                file: "start-stop-stopper-0.2.0.nacb".to_owned(),
                size: 400_000,
                sha256: hash,
                min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
            },
        ],
    };
    launcher.handle(Event::UpdateManifestLoaded(Some(manifest)), Duration::from_secs(10));
    launcher.handle(
        Event::Unit(
            AppId::parse("drive-in").unwrap(),
            UnitSnapshot { active_state: ActiveState::Active, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    launcher.handle(
        Event::Unit(
            AppId::parse("start-stop-stopper").unwrap(),
            UnitSnapshot { active_state: stopper_state, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    open_app_info(&mut launcher);
    // Scroll down two rows (204 px) so Light Foot, Drive-in, and Start/Stop Stopper are visible.
    launcher.handle(Event::TouchDown { x: 400, y: 320 }, Duration::from_secs(12));
    launcher.handle(Event::TouchMove { x: 400, y: 116 }, Duration::from_secs(12));
    launcher.handle(Event::TouchUp { x: 400, y: 116 }, Duration::from_secs(12));
    launcher
}

#[test]
fn app_info_stop_states_match_reference_pictures() {
    let icons = sample_icons();
    let mut picture = Picture::new();

    // 1. Running app without switches ("Drive-in") alongside Launcher & Light Foot.
    let apps = vec![
        sample_app("light-foot", "Light Foot", "0.1.0", AppKind::Top, false, false),
        sample_app("drive-in", "Drive-in", "0.1.0", AppKind::Window, false, false),
    ];
    let mut running = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    running.set_launcher_version(AppVersion::parse("0.1.0").unwrap());
    running.handle(
        Event::Unit(
            AppId::parse("drive-in").unwrap(),
            UnitSnapshot { active_state: ActiveState::Active, ..UnitSnapshot::default() },
        ),
        Duration::from_secs(10),
    );
    open_app_info(&mut running);
    draw_page(&running.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-stop-running"));

    // 2. Fullest row: longest name, version, Stop button, both switches, Update to, and Revert.
    let full = stop_test_launcher(ActiveState::Active);
    draw_page(&full.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-full"));

    // 3. Same view with Start/Stop Stopper in "Stopping…" state.
    let stopping = stop_test_launcher(ActiveState::Deactivating);
    draw_page(&stopping.page(), &icons, &mut picture);
    assert_picture(&picture, golden_base("app-info-stopping"));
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
