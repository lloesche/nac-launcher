//! Release channels on the `"App info"` page: which version a row offers, and the menu.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use nac_launcher::launcher::{Action, Event, Launcher, Memory};
use nac_launcher::layout::{
    APP_INFO_LAYOUT, AppInfoPageView, HitTarget, InfoRowAction, InfoRowTarget, InfoRowView,
    PageContent, Screen,
};
use nac_launcher::manifest::{AppId, AppKind, AppManifest, AppVersion};
use nac_launcher::settings::LauncherSettings;
use nac_launcher::update::channel::Channel::{self, Development, Stable};
use nac_launcher::update::manifest::{AppPackage, LauncherPackage, UpdateManifest};
use nac_launcher::update::status::{UpdateOp, UpdatePhase, UpdateStatus};

/// Middle of the release channel field.
const FIELD_X: i32 = 507;
const NOW: Duration = Duration::from_secs(10);

fn id(s: &str) -> AppId {
    AppId::parse(s).unwrap()
}

fn version(s: &str) -> AppVersion {
    AppVersion::parse(s).unwrap()
}

/// A manifest whose launcher and `apps` have version `v`.
fn release(v: &str, apps: &[&str]) -> UpdateManifest {
    UpdateManifest {
        release: "latest".to_owned(),
        launcher: LauncherPackage {
            version: version(v),
            file: String::new(),
            sha256: String::new(),
        },
        apps: apps
            .iter()
            .map(|app| AppPackage {
                id: id(app),
                name: (*app).to_owned(),
                version: version(v),
                file: String::new(),
                sha256: String::new(),
            })
            .collect(),
    }
}

/// The `"App info"` page of a launcher 0.1.0 with the bundled apps `a` 0.1.0 and `b` 0.1.0.57, and
/// `own`, an app of somebody else.
fn launcher() -> Launcher {
    let app = |name: &str, v: &str| AppManifest {
        id: id(name),
        version: version(v),
        name: name.to_owned(),
        icon: None,
        program: name.to_owned(),
        kind: AppKind::Task,
        on_boot: false,
        on_ignition: false,
        dir: PathBuf::from(format!("/mnt/mmc_ovip_rw/apps/{name}.app")),
    };
    let apps = vec![app("a", "0.1.0"), app("b", "0.1.0.57"), app("own", "3.0.0")];
    let mut l = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
    l.set_launcher_version(version("0.1.0"));
    l.set_update_inventory(BTreeMap::new(), BTreeSet::from([id("a"), id("b")]));
    l.handle(Event::Visible(true), NOW);
    tap(&mut l, 700, 400);
    assert_eq!(l.page().screen(), Screen::AppInfo);
    l
}

fn load(l: &mut Launcher, manifests: &[(Channel, UpdateManifest)]) {
    l.handle(Event::UpdateManifestsLoaded(manifests.iter().cloned().collect()), NOW);
}

fn both_channels() -> [(Channel, UpdateManifest); 2] {
    [
        (Stable, release("0.1.0", &["a", "b", "new"])),
        (Development, release("0.1.0.58", &["a", "b"])),
    ]
}

fn tap(l: &mut Launcher, x: i32, y: i32) -> Vec<Action> {
    l.handle(Event::TouchDown { x, y }, NOW);
    l.handle(Event::TouchUp { x, y }, NOW)
}

/// Drags the list up by `rows`.
fn scroll(l: &mut Launcher, rows: i32) {
    let (x, y) = (200, 300 - rows * APP_INFO_LAYOUT.row_height);
    l.handle(Event::TouchDown { x, y: 300 }, NOW);
    l.handle(Event::TouchMove { x, y }, NOW);
    l.handle(Event::TouchUp { x, y }, NOW);
}

fn info(l: &Launcher) -> AppInfoPageView {
    match l.page().content {
        PageContent::AppInfo(info) => info,
        PageContent::Grid(_) => panic!("not on App info"),
    }
}

fn row(l: &Launcher, name: &str) -> InfoRowView {
    info(l).rows.into_iter().find(|r| r.name == name).unwrap()
}

/// Chooses `channel` in the row `name`, which has to be visible.
fn choose(l: &mut Launcher, name: &str, channel: Channel) -> Vec<Action> {
    assert!(tap(l, FIELD_X, row(l, name).y + 50).is_empty());
    let menu = info(l).channel_menu.expect("the menu is open");
    let (_, top) = menu.items().find(|&(c, _)| c == channel).unwrap();
    tap(l, FIELD_X, top + 30)
}

fn poll(l: &mut Launcher, active: bool, op: UpdateOp, phase: UpdatePhase) {
    let status = Some(UpdateStatus { op, phase, percent: None, message: String::new() });
    l.handle(Event::UpdatePoll { active, status }, NOW);
}

#[test]
fn each_row_offers_the_version_of_its_channel_also_an_older_one() {
    let mut l = launcher();
    // Nothing is known before a check, whatever is chosen.
    assert_eq!(choose(&mut l, "a", Development), [Action::SaveSettings]);
    assert!(info(&l).rows.iter().all(|r| r.action == InfoRowAction::Blank));
    choose(&mut l, "a", Stable);

    load(&mut l, &both_channels());
    assert_eq!(row(&l, "Launcher").action, InfoRowAction::UpToDate);
    assert_eq!(row(&l, "a").action, InfoRowAction::UpToDate);
    // The way back from development to stable.
    assert_eq!(row(&l, "b").action, InfoRowAction::Update("0.1.0".to_owned()));
    assert_eq!(row(&l, "own").action, InfoRowAction::Blank);

    // Another channel changes its row at once, and no other.
    let before = info(&l).rows;
    assert_eq!(choose(&mut l, "a", Development), [Action::SaveSettings]);
    assert_eq!(l.settings().app_channel(&id("a")), Development);
    assert_eq!(row(&l, "a").action, InfoRowAction::Update("0.1.0.58".to_owned()));
    assert_eq!(row(&l, "Launcher"), before[0]);
    assert_eq!(row(&l, "b"), before[2]);

    assert_eq!(choose(&mut l, "Launcher", Development), [Action::SaveSettings]);
    assert_eq!(l.settings().launcher_channel, Development);
    assert_eq!(row(&l, "Launcher").action, InfoRowAction::Update("0.1.0.58".to_owned()));

    // The same channel again is no change.
    assert!(choose(&mut l, "a", Development).is_empty());
}

#[test]
fn a_channel_without_a_manifest_offers_nothing_while_the_other_does() {
    let mut l = launcher();
    choose(&mut l, "b", Development);
    load(&mut l, &both_channels()[1..]);
    assert_eq!(row(&l, "a").action, InfoRowAction::Blank);
    assert_eq!(row(&l, "b").action, InfoRowAction::Update("0.1.0.58".to_owned()));
}

#[test]
fn an_app_that_is_not_installed_has_one_row_and_is_installed_from_its_channel() {
    let mut l = launcher();
    load(&mut l, &both_channels());
    assert_eq!(info(&l).rows.iter().filter(|r| r.name == "new").count(), 1);
    assert_eq!(row(&l, "new").action, InfoRowAction::Install);

    // Scroll to the last row. Development doesn't have the app.
    scroll(&mut l, 2);
    choose(&mut l, "new", Development);
    assert_eq!(row(&l, "new").action, InfoRowAction::Blank);
    choose(&mut l, "new", Stable);
    let y = row(&l, "new").y + 50;
    let install = UpdateOp::App { id: id("new"), channel: Stable };
    assert_eq!(tap(&mut l, 345, y), [Action::StartUpdate(install)]);
}

#[test]
fn a_channel_without_a_build_has_a_notice_only_if_a_row_needs_it() {
    let notice = |l: &Launcher| info(l).footer_notice.map(|n| (n.text, n.is_error));
    let no_stable = Some(("No stable build yet".to_owned(), false));
    let mut l = launcher();
    assert_eq!(tap(&mut l, 200, 395), [Action::StartUpdate(UpdateOp::Check)]);
    poll(&mut l, false, UpdateOp::Check, UpdatePhase::Done);
    load(&mut l, &both_channels()[1..]);
    assert_eq!(notice(&l), no_stable);
    for name in ["Launcher", "a", "b"] {
        assert_eq!(notice(&l), no_stable);
        choose(&mut l, name, Development);
    }
    // `own` is stable, too, but nothing here updates it.
    assert_eq!(notice(&l), None);
    choose(&mut l, "b", Stable);
    assert_eq!(notice(&l), no_stable);
}

#[test]
fn updates_come_from_the_rows_channel() {
    let mut l = launcher();
    choose(&mut l, "b", Development);
    choose(&mut l, "Launcher", Development);
    load(&mut l, &both_channels());
    let y = row(&l, "b").y + 50;
    let update = UpdateOp::App { id: id("b"), channel: Development };
    assert_eq!(tap(&mut l, 345, y), [Action::StartUpdate(update.clone())]);
    poll(&mut l, false, update, UpdatePhase::Done);
    let y = row(&l, "Launcher").y + 50;
    assert_eq!(tap(&mut l, 345, y), [Action::StartUpdate(UpdateOp::Launcher(Development))]);
}

#[test]
fn a_tap_outside_or_a_drag_closes_the_menu_and_does_nothing_else() {
    let mut l = launcher();
    load(&mut l, &both_channels());
    // Another row's status and channel, the own field, the header, and the whole footer.
    for (x, y) in [(345, 315), (FIELD_X, 315), (FIELD_X, 111), (300, 10), (200, 395), (700, 400)] {
        tap(&mut l, FIELD_X, 111);
        assert!(info(&l).channel_menu.is_some());
        assert_eq!(l.page().hit_test(x, y), Some(HitTarget::CloseChannelMenu));
        assert!(tap(&mut l, x, y).is_empty(), "({x}, {y})");
        assert_eq!(info(&l).channel_menu, None, "({x}, {y})");
    }

    // The corner of the unit's back arrow is never ours.
    tap(&mut l, FIELD_X, 111);
    assert_eq!(l.page().hit_test(40, 400), None);
    tap(&mut l, 40, 400);
    assert!(info(&l).channel_menu.is_some());

    // A drag that starts on the menu closes it and scrolls.
    l.handle(Event::TouchDown { x: FIELD_X, y: 250 }, NOW);
    l.handle(Event::TouchMove { x: FIELD_X, y: 160 }, NOW);
    assert_eq!(info(&l).channel_menu, None);
    assert!(l.handle(Event::TouchUp { x: FIELD_X, y: 160 }, NOW).is_empty());
    assert_eq!(l.page().scroll_px, APP_INFO_LAYOUT.row_height);

    // Leaving the page closes it, too.
    tap(&mut l, FIELD_X, 111);
    l.handle(Event::Visible(false), NOW);
    tap(&mut l, 700, 400);
    assert_eq!(info(&l).channel_menu, None);
}

#[test]
fn a_list_that_changes_under_a_finger_closes_the_menu_and_does_nothing_else() {
    let mut l = launcher();
    load(&mut l, &both_channels());
    tap(&mut l, FIELD_X, 111);
    // The finger is on the status of row `b`, which offers an update.
    let (x, y) = (345, row(&l, "b").y + 50);
    assert_eq!(row(&l, "b").action, InfoRowAction::Update("0.1.0".to_owned()));
    l.handle(Event::TouchDown { x, y }, NOW);
    load(&mut l, &both_channels());
    assert_eq!(info(&l).channel_menu, None);
    assert!(l.handle(Event::TouchUp { x, y }, NOW).is_empty());
    assert!(!l.is_update_busy());
}

#[test]
fn the_menu_opens_below_the_first_row_and_above_the_others() {
    let mut l = launcher();
    for (y, top) in [(60, 145), (162, 51), (264, 153)] {
        tap(&mut l, FIELD_X, y + 50);
        let menu = info(&l).channel_menu.unwrap();
        assert_eq!(menu.frame().y, top);
        // Both entries fill the menu, one half each.
        let hit = |y| match l.page().hit_test(FIELD_X, y) {
            Some(HitTarget::ChooseChannel { channel, .. }) => Some(channel),
            _ => None,
        };
        assert_eq!([top - 1, top, top + 63].map(hit), [None, Some(Stable), Some(Stable)]);
        assert_eq!(
            [top + 64, top + 127, top + 128].map(hit),
            [Some(Development), Some(Development), None]
        );
        tap(&mut l, 20, 100);
    }
}

#[test]
fn only_the_channel_of_the_row_that_is_being_updated_is_locked() {
    let mut l = launcher();
    load(&mut l, &both_channels());
    for op in [UpdateOp::App { id: id("a"), channel: Stable }, UpdateOp::Revert(id("a"))] {
        poll(&mut l, true, op, UpdatePhase::Installing);
        assert_eq!(l.page().hit_test(FIELD_X, 212), None);
        assert!(!row(&l, "a").channel_enabled());
        // No second operation, but another row's channel can be chosen.
        assert_eq!(l.page().hit_test(345, 314), None);
        assert_eq!(
            l.page().hit_test(FIELD_X, 314),
            Some(HitTarget::OpenChannelMenu(InfoRowTarget::App(id("b"))))
        );
    }
    poll(&mut l, true, UpdateOp::Launcher(Stable), UpdatePhase::Downloading);
    assert_eq!(l.page().hit_test(FIELD_X, 111), None);
    assert!(l.page().hit_test(FIELD_X, 212).is_some());
}

#[test]
fn a_list_that_gets_shorter_leaves_no_empty_page() {
    let mut l = launcher();
    load(&mut l, &both_channels());
    scroll(&mut l, 2);
    assert_eq!(l.page().scroll_px, 2 * APP_INFO_LAYOUT.row_height);
    load(&mut l, &[]);
    assert_eq!(l.page().scroll_px, APP_INFO_LAYOUT.row_height);
}
