# The interface for apps

What `nac-app` and `nac-draw` show to someone who writes an app. What happens behind it is in
[`design.md`](design.md).

- **The easy way is the safe and the fast way.** What is difficult to do right is done by the library,
  and there is no second way that leaves it out.
- **An app is data and a few plain functions.** No loop, no threads, no handles, nothing to clean up.
  So it can be tested without a unit, its pictures included.
- **Nothing is there for later.** A function is added with the first app that needs it.

## Putting a switch where it belongs

```rust
use nac_app::{Position, Switch};

fn main() -> std::process::ExitCode {
    nac_app::ensure(Switch::StopStart, Position::Off)
}
```

That is the whole app. It looks where the switch is, presses if needed, waits for the car to confirm,
and tries again, three times at most. Then it ends, and the launcher shows how it went:
"Stop and Start is off", or a sentence that says why not. `design.md` has the rules.

```rust
/// Brings `switch` into `position` and ends. Returns what `main` returns.
pub fn ensure(switch: Switch, position: Position) -> ExitCode;

pub enum Switch { StopStart }
pub enum Position { On, Off }
```

## A dashboard

```rust
use nac_app::{number, signal, Align, Canvas, Car, Color, Dashboard, Shape, TextStyle};

const BIG: TextStyle = TextStyle::readout(120.0, Color::rgb(0xffffff)).align(Align::Center);

struct Speedometer;

impl Dashboard for Speedometer {
    fn draw(&self, car: &Car, canvas: &mut Canvas) {
        let (width, height) = canvas.size();
        let centre = (width / 2.0, height / 2.0);
        canvas.still(dial);
        canvas.text(&number(car.get(signal::SPEED_KMH), 0), centre, &BIG);
    }
}

/// The part that never changes.
fn dial(canvas: &mut Canvas) { … }

fn main() -> std::process::ExitCode {
    nac_app::dashboard(Speedometer)
}
```

```rust
pub fn dashboard(app: impl Dashboard) -> ExitCode;

pub trait Dashboard {
    /// Draws the whole picture. The library calls it only while the top screen shows the app, and
    /// shows the result only if it differs from the picture before.
    fn draw(&self, car: &Car, canvas: &mut Canvas);

    /// Takes the app's own data on by one step: 30 times a second, also while the app isn't shown.
    /// `elapsed` is the time since the step before.
    fn update(&mut self, car: &Car, elapsed: Duration) {}

    /// The ignition was switched on: a new trip begins.
    fn ignition_on(&mut self) {}

    /// How the app is, for the launcher's page. The library adds lost connections by itself.
    fn health(&self) -> Health { Health::Ok }
}

pub enum Health { Ok, Degraded(String) }
```

An app that only shows the car's values has no data of its own and needs `draw` alone. So it can't go
on showing a value that is gone.

## A window on the touchscreen

An app with `kind = "window"` in `app.toml` lives on while its window is closed (for example, while
a film plays on the top screen). The library owns the Wayland surface and hands it back to the
launcher in the right order when closed, covered, or stopped.

```rust
pub fn window(app: impl WindowApp) -> ExitCode;
pub fn gles_window(app: impl WindowApp) -> ExitCode;

pub trait WindowApp {
    /// Draws the page (800x425). Called while the window is `Open` (and once for the first frame
    /// if covered at open) and shown only if the picture changed.
    fn draw(&self, canvas: &mut Canvas) {}
    /// Optional NV12 video frame drawn on the GPU behind `draw` when running under `gles_window`.
    fn video_frame(&self) -> Option<Nv12Frame> { None }
    /// CPU-side handover timings (`upload_us`, `submit_us`) reported by `gles_window`.
    fn on_submit_timing(&mut self, timing: SubmitTiming) {}
    /// Whether the app wants the top screen (`gles_window` only), asked at every step.
    fn wants_top_screen(&self) -> bool { false }
    /// The video frame for the top screen, asked at every step while the app has it.
    fn top_frame(&self) -> Option<Nv12Frame> { None }
    /// The launcher's answer, and the loss of the top screen later on.
    fn top_screen(&mut self, notice: TopNotice) {}
    /// Whether the program may be started afresh without the user losing anything.
    fn is_idle(&self) -> bool { true }
    /// A finger touch on the touchscreen, in canvas pixels.
    fn touch(&mut self, touch: Touch) {}
    /// 30 steps a second, also while the window is `Covered` or `Closed`.
    /// Return `WindowAction::Close` to give the touchscreen back to the launcher; the app keeps running.
    fn update(&mut self, car: &Car, window: Window, elapsed: Duration) -> WindowAction {
        WindowAction::Keep
    }
    /// The ignition was switched on: a new trip begins.
    fn ignition_on(&mut self) {}
    /// How the app is, for the launcher's page. The library adds lost connections by itself.
    fn health(&self) -> Health { Health::Ok }
}

pub enum Window { Open, Covered, Closed }
pub enum WindowAction { Keep, Close }
pub enum TopNotice { Yours, Lost }
pub enum Touch { Down { x: i32, y: i32 }, Move { x: i32, y: i32 }, Up { x: i32, y: i32 }, Cancel }
```

`update` goes on while the window is closed, so an app that has nothing to do then should do
nothing and return `WindowAction::Keep`. Meanwhile, the launcher's row shows the app's `Health`,
or `"Running"`. Tapping the row again opens the window without restarting the app. The unit's
bottom-left arrow closes the whole Connect Apps area and leaves the app open behind it, so an app
needs its own way back ending in `WindowAction::Close`. The accelerometer (`FORWARD_G`,
`SIDEWAYS_G`) is not available in `WindowApp` (dashboards only).

### Video on the top screen

An app under `gles_window` can show video on the top screen, whether its window is open or not:

- It returns `true` from `wants_top_screen`. The launcher stops the dashboard, the library opens the
  screen, which takes several seconds, and the app gets `TopNotice::Yours` once a picture can be
  shown there. Until then the video can go on on the touchscreen.
- From then on, `top_frame` is shown alone on black, scaled and centred for the cluster's full or
  half view. `None` shows nothing, so the map is back. While paused, the app goes on returning the
  same frame. The library hides the picture for pop-ups and while the cluster shows something else.
- To move the video back, the app returns `None` but keeps wanting the screen: each new opening
  costs about 14 MB that the unit's libraries never give back. Returning `false` from
  `wants_top_screen` gives the screen back. After five openings the program is started afresh as
  soon as its window is closed, it doesn't want the screen and `is_idle` says that nothing would be
  lost, such as a paused film.
- `TopNotice::Lost` means that the driver chose a dashboard, that no answer came within 10 s, or that
  the screen didn't open within 10 s after that. The library takes the picture away by itself, and
  asks again only after `wants_top_screen` was `false`.

## The car

```rust
impl Car {
    /// The signal's value, or `None` if it isn't known now.
    pub fn get<T: Copy>(&self, signal: Signal<T>) -> Option<T>;

    /// Each value that has come since the step before, with how long ago it came. For measuring:
    /// `get` only knows the last one.
    pub fn arrivals<T: Copy>(&self, signal: Signal<T>) -> impl Iterator<Item = (Duration, T)>;
}

/// The value with `decimals` digits after the point, or "--" if it is unknown.
pub fn number(value: Option<f32>, decimals: usize) -> String;
```

A signal's name carries its unit: `SPEED_KMH`, `ENGINE_RPM`, `CONSUMPTION_L_PER_100KM`. Its
documentation says where it comes from and whether its meaning was confirmed in a car. The first use
of a signal subscribes to it, so it is unknown for a moment then.

## Drawing

Lengths are pixels. Angles are degrees, clockwise from three o'clock. The canvas is 768x400 or
384x400, as the cluster shows it, and starts black.

```rust
pub type Point = (f32, f32);
pub type Size = (f32, f32);

impl Canvas {
    pub fn size(&self) -> Size;
    pub fn fill(&mut self, shape: Shape, color: Color);
    /// Lines and arcs have round ends.
    pub fn stroke(&mut self, shape: Shape, width: f32, color: Color);
    pub fn text(&mut self, text: &str, at: Point, style: &TextStyle);
    /// `at` is the picture's top left corner.
    pub fn image(&mut self, image: &Image, at: Point, size: Size);
    /// Draws with the origin at `at`, turned by `degrees`: needles, tiles.
    pub fn place(&mut self, at: Point, degrees: f32, draw: impl FnOnce(&mut Canvas));
    /// Draws a part that never changes. It is drawn once for each size of the canvas and kept on the
    /// graphics chip. It covers the whole canvas, wherever it is called.
    pub fn still(&mut self, draw: fn(&mut Canvas));
}

/// A plain value, cheap to make anew for each picture.
#[derive(Clone, Copy)]
pub struct Shape<'a> { … }
impl<'a> Shape<'a> {
    pub fn circle(centre: Point, radius: f32) -> Self;
    /// Filled, it is a piece of cake.
    pub fn arc(centre: Point, radius: f32, from: f32, sweep: f32) -> Self;
    pub fn rectangle(at: Point, size: Size, corner: f32) -> Self;
    pub fn line(points: &'a [Point]) -> Self;
    pub fn polygon(points: &'a [Point]) -> Self;
}

impl Color {
    pub const fn rgb(hex: u32) -> Self;
    pub const fn alpha(self, alpha: f32) -> Self;
}

impl TextStyle {
    /// Text that starts at its point and is centred on it vertically.
    pub const fn new(size: f32, color: Color) -> Self;
    /// The same in the wide font for values that are read at a glance.
    pub const fn readout(size: f32, color: Color) -> Self;
    pub const fn align(self, align: Align) -> Self;
    /// Its point is on the line the text stands on: for texts of different sizes side by side.
    pub const fn on_baseline(self) -> Self;
    pub fn width(&self, text: &str) -> f32;
}

/// A picture, decoded once and cheap to clone.
impl Image {
    pub fn from_png(png: &[u8]) -> Result<Self, BadImage>;
}
```

`still` takes a function, not a closure: it can't use the app's data, so a part that does change
doesn't compile there. Nothing in `Canvas` can fail or has to be undone. What has a coordinate or a size
beyond 10,000 pixels, or a number that isn't finite, isn't drawn. All digits have the same width.

## Testing a dashboard

```rust
#[test]
fn shows_dashes_without_a_speed() {
    assert_pictures(&Speedometer, &Car::unknown(), "tests/unknown");
}

#[test]
fn shows_the_speed() {
    let car = Car::unknown().with(signal::SPEED_KMH, 83.4);
    assert_pictures(&Speedometer, &car, "tests/driving");
}
```

`assert_pictures` draws both sizes on the PC and compares them with the stored `…-full.png` and
`…-half.png`. If there are none yet, it writes them, to be looked at, and fails.

## Keeping something

Settings live in `/mnt/mmc_ovip_rw/settings/<id>.toml` and stay through updates and reverts. Use
`#[serde(default)]` on the settings struct so unknown keys are ignored and missing keys take their
default when moving between versions.

```rust
/// One small document per app (`/mnt/mmc_ovip_rw/settings/<id>.toml`). After a power cut there is
/// the old or the new one.
impl<T: Serialize + DeserializeOwned + Default> Store<T> {
    pub fn open() -> Self;
    /// For tests: nothing is written.
    pub fn in_memory(value: T) -> Self;
    pub fn get(&self) -> &T;
    /// Changes the document. It is written in the background: at once, but at most once a minute, and
    /// when the app ends.
    pub fn change(&mut self, edit: impl FnOnce(&mut T));
    /// Whether the last writing failed, because the storage is full or read-only.
    pub fn failed(&self) -> bool;
}
```

## Broken data

A panic ends the app, and systemd starts it again. Where the code of others reads data that may be
broken, such as a picture from a server, it needn't come to that:

```rust
/// Runs `run` and returns `None` if it panics, which is only logged.
pub fn catch_panic<T>(run: impl FnOnce() -> T + UnwindSafe) -> Option<T>;
```
