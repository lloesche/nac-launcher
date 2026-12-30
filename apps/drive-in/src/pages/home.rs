//! The main page: the pinned libraries on the left, and the chosen one beside them.

use std::time::Duration;

use nac_app::{Canvas, Point};

use super::geometry::{HEIGHT, Rect, Strip, UNIT_BACK, WIDTH};
use super::gesture::Gesture;
use super::grid::Grid;
use super::icons::Icon;
use super::load::Load;
use super::look::{self, ACCENT, BACKGROUND, BAR, NO_LIBRARY, PRIMARY, RULE, SECONDARY};
use super::pictures::{Pictures, Wanted};
use super::pins::library_icon;
use super::scroll::Scroll;
use super::shelves::Shelves;
use super::view::{Go, View};
use crate::plex::{Failure, Item, Library, Request, Shelf};

pub const RAIL_WIDTH: f32 = 72.0;
pub const TABS_HEIGHT: f32 = 52.0;
/// The middle of the space beside the bar.
pub const CONTENT_MIDDLE: f32 = (RAIL_WIDTH + WIDTH) / 2.0;

const RAIL: Strip = Strip { first: 3.0, pitch: 64.0, from: 0.0, to: ALL_APPS.y };
const RAIL_CENTRE: f32 = 35.0;
const RAIL_LINE: Rect = Rect::new(RAIL_WIDTH - 1.0, 0.0, 1.0, UNIT_BACK.y);
const MARK_HEIGHT: f32 = 44.0;
/// These two are right above the unit's back arrow.
const ALL_APPS: Rect = Rect::new(0.0, SETTINGS.y - BUTTON_HEIGHT, RAIL_WIDTH, BUTTON_HEIGHT);
const SETTINGS: Rect = Rect::new(0.0, UNIT_BACK.y - BUTTON_HEIGHT, RAIL_WIDTH, BUTTON_HEIGHT);
const BUTTON_HEIGHT: f32 = 64.0;

const TAB_WIDTH: f32 = 200.0;
const TAB_BASELINE: f32 = 34.0;
const TAB_MARK_INSET: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Recommended,
    Library,
}

impl Tab {
    const ALL: [(Self, &str); 2] = [(Self::Recommended, "Recommended"), (Self::Library, "Library")];

    fn place(self) -> Rect {
        let x = match self {
            Self::Recommended => 218.0,
            Self::Library => 418.0,
        };
        Rect::new(x, 0.0, TAB_WIDTH, TABS_HEIGHT)
    }

    fn at(at: Point) -> Option<Self> {
        Self::ALL.iter().map(|&(tab, _)| tab).find(|tab| tab.place().contains(at))
    }
}

pub struct Home {
    libraries: Load<Library>,
    /// Keys, some of which the server may no longer have.
    pinned: Vec<String>,
    shown: Vec<Contents>,
    selected: usize,
    tab: Tab,
    rail: Scroll,
}

/// One pinned library with what was loaded of it.
struct Contents {
    library: Library,
    shelves: Shelves,
    grid: Grid,
}

impl Contents {
    fn new(library: Library) -> Self {
        Self { library, shelves: Shelves::new(), grid: Grid::new() }
    }
}

impl Home {
    pub fn new(pinned: Vec<String>) -> Self {
        Self {
            libraries: Load::default(),
            pinned,
            shown: Vec::new(),
            selected: 0,
            tab: Tab::Recommended,
            rail: Scroll::default(),
        }
    }

    /// What was loaded of a library stays, and so does the chosen one.
    pub fn set_libraries(&mut self, libraries: Vec<Library>) {
        let selected = self.current().map(|contents| contents.library.key.clone());
        let mut before = std::mem::take(&mut self.shown);
        for library in libraries.iter().filter(|library| self.pinned.contains(&library.key)) {
            let known = before.iter().position(|contents| contents.library.key == library.key);
            self.shown.push(match known {
                Some(at) => Contents { library: library.clone(), ..before.swap_remove(at) },
                None => Contents::new(library.clone()),
            });
        }
        let stayed = |contents: &Contents| Some(&contents.library.key) == selected.as_ref();
        self.selected = self.shown.iter().position(stayed).unwrap_or(0);
        self.rail.set_limit(RAIL.limit(self.shown.len()));
        self.libraries.set(libraries);
    }

    /// None of the pinned libraries exists any more.
    pub fn has_no_library(&self) -> bool {
        !self.libraries.wanted() && self.shown.is_empty()
    }

    pub fn set_items(&mut self, library: &str, items: Vec<Item>) {
        if let Some(contents) = self.find(library) {
            contents.grid.set(items);
        }
    }

    pub fn set_shelves(&mut self, library: &str, shelves: Vec<Shelf>) {
        if let Some(contents) = self.find(library) {
            contents.shelves.set(shelves);
        }
    }

    fn find(&mut self, library: &str) -> Option<&mut Contents> {
        self.shown.iter_mut().find(|contents| contents.library.key == library)
    }

    fn current(&self) -> Option<&Contents> {
        self.shown.get(self.selected)
    }

    fn current_mut(&mut self) -> Option<&mut Contents> {
        self.shown.get_mut(self.selected)
    }

    fn takes_all(&self) -> bool {
        self.tab == Tab::Library && self.current().is_some_and(|contents| contents.grid.takes_all())
    }

    fn tap_rail(&mut self, y: f32) {
        if let Some(index) = RAIL.tapped(y, self.rail.offset(), self.shown.len()) {
            self.selected = index;
        }
    }

    fn content_gesture(&mut self, gesture: Gesture) -> Option<Go> {
        let tab = self.tab;
        match self.current_mut() {
            Some(contents) => match tab {
                Tab::Recommended => contents.shelves.gesture(gesture),
                Tab::Library => contents.grid.gesture(gesture),
            },
            None => {
                let gap = self.libraries.gap()?;
                if look::retry_tapped(CONTENT_MIDDLE, gap, gesture) {
                    self.libraries.retry();
                }
                None
            }
        }
    }

    fn draw_tabs(&self, canvas: &mut Canvas) {
        look::fill(canvas, Rect::new(RAIL_WIDTH, 0.0, WIDTH, TABS_HEIGHT), BACKGROUND);
        look::fill(canvas, Rect::new(82.0, TABS_HEIGHT - 1.0, 710.0, 1.0), RULE);
        for (tab, name) in Tab::ALL {
            let place = tab.place();
            let color = if tab == self.tab { ACCENT } else { PRIMARY };
            let style = look::centred(22.0, color);
            canvas.text(name, (place.centre().0, TAB_BASELINE), &style);
            if tab == self.tab {
                let (x, width) = (place.x + TAB_MARK_INSET, place.width - 2.0 * TAB_MARK_INSET);
                look::fill(canvas, Rect::new(x, TABS_HEIGHT - 4.0, width, 3.0), ACCENT);
            }
        }
    }

    fn draw_rail(&self, canvas: &mut Canvas) {
        look::fill(canvas, Rect::new(0.0, 0.0, RAIL_WIDTH, HEIGHT), BAR);
        for index in RAIL.visible(self.rail.offset(), self.shown.len()) {
            let middle = RAIL.position(index, self.rail.offset()) + RAIL.pitch / 2.0;
            let selected = index == self.selected;
            let color = if selected { ACCENT } else { SECONDARY };
            library_icon(self.shown[index].library.kind).draw(canvas, (RAIL_CENTRE, middle), color);
            if selected {
                let y = middle - MARK_HEIGHT / 2.0;
                look::fill(canvas, Rect::new(0.0, y, 4.0, MARK_HEIGHT), ACCENT);
            }
        }
        look::fill(canvas, Rect::new(0.0, RAIL.to, RAIL_WIDTH, HEIGHT - RAIL.to), BAR);
        look::fill(canvas, RAIL_LINE, RULE);
        for (button, icon) in [(ALL_APPS, Icon::AllApps), (SETTINGS, Icon::Settings)] {
            icon.draw(canvas, (RAIL_CENTRE, button.centre().1), SECONDARY);
        }
    }
}

impl View for Home {
    fn needs(&self) -> Option<Request> {
        if self.libraries.wanted() {
            return Some(Request::Libraries);
        }
        let contents = self.current()?;
        let library = contents.library.key.clone();
        match self.tab {
            Tab::Recommended => {
                contents.shelves.shelves.wanted().then_some(Request::Shelves { library })
            }
            Tab::Library => contents.grid.items.wanted().then_some(Request::Items { library }),
        }
    }

    fn fail(&mut self, why: Failure) {
        // While the list of libraries is only renewed, what is missing beside it failed as well.
        self.libraries.fail(why);
        let tab = self.tab;
        if let Some(contents) = self.current_mut() {
            match tab {
                Tab::Recommended => contents.shelves.shelves.fail(why),
                Tab::Library => contents.grid.items.fail(why),
            }
        }
    }

    fn outdate(&mut self) {
        self.libraries.outdate();
        for contents in &mut self.shown {
            contents.shelves.shelves.outdate();
            contents.grid.items.outdate();
        }
    }

    fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        if self.takes_all() {
            return self.content_gesture(gesture);
        }
        match gesture {
            Gesture::Tap(at) if SETTINGS.contains(at) => return Some(Go::Settings),
            Gesture::Tap(at) if ALL_APPS.contains(at) => return Some(Go::AllApps),
            Gesture::Tap((x, y)) if x < RAIL_WIDTH => self.tap_rail(y),
            Gesture::Tap(at) if let Some(tab) = Tab::at(at) => self.tab = tab,
            Gesture::Drag { start, by, .. } if start.0 < RAIL_WIDTH => self.rail.drag(by.1),
            Gesture::Tap(_) | Gesture::Drag { .. } => return self.content_gesture(gesture),
            Gesture::Drop { .. } | Gesture::Cancel => {
                self.rail.release();
                return self.content_gesture(gesture);
            }
        }
        None
    }

    fn catch(&mut self, at: Point) -> bool {
        if at.0 < RAIL_WIDTH {
            return at.1 < RAIL.to && !self.takes_all() && self.rail.stop();
        }
        let tab = self.tab;
        self.current_mut().is_some_and(|contents| match tab {
            Tab::Recommended => contents.shelves.catch(at),
            Tab::Library => contents.grid.catch(at),
        })
    }

    fn step(&mut self, elapsed: Duration) -> bool {
        let rail = self.rail.step(elapsed);
        let contents = self
            .current_mut()
            .is_some_and(|contents| contents.shelves.step(elapsed) | contents.grid.step(elapsed));
        rail | contents
    }

    fn pictures(&self) -> Wanted {
        match (self.current(), self.tab) {
            (None, _) => Wanted::default(),
            (Some(contents), Tab::Recommended) => contents.shelves.pictures(),
            (Some(contents), Tab::Library) => contents.grid.pictures(),
        }
    }

    fn draw(&self, canvas: &mut Canvas, pictures: &Pictures) {
        // The canvas can't clip: what scrolls comes first, and the bars cover its edges.
        match (self.current(), self.tab) {
            (Some(contents), Tab::Recommended) => contents.shelves.draw(canvas, pictures),
            (Some(contents), Tab::Library) => contents.grid.draw(canvas, pictures),
            (None, _) => {
                if let Some(gap) = self.libraries.gap() {
                    look::gap(canvas, CONTENT_MIDDLE, gap, NO_LIBRARY);
                }
            }
        }
        self.draw_tabs(canvas);
        self.draw_rail(canvas);
        if let (Some(contents), Tab::Library) = (self.current(), self.tab) {
            contents.grid.draw_letters(canvas);
        }
    }
}
