//! Minimal `kind = "window"` test app for live handover integration tests on an emulated unit.
//!
//! Draws a solid colour chosen from `NAC_APP_ID` (`win-a` = green, `win-b` = magenta) and closes
//! its own window when tapped on the left half of the touchscreen (keeping the process alive).

use std::process::ExitCode;
use std::time::Duration;

use nac_app::{Canvas, Car, Color, Shape, Touch, Window, WindowAction, WindowApp};

struct ColorWindow {
    color: u32,
    close_requested: bool,
}

impl WindowApp for ColorWindow {
    fn draw(&self, canvas: &mut Canvas) {
        let size = canvas.size();
        canvas.fill(Shape::rectangle((0.0, 0.0), size, 0.0), Color::rgb(self.color));
    }

    fn touch(&mut self, touch: Touch) {
        if let Touch::Down { x, .. } = touch
            && x < 400
        {
            self.close_requested = true;
        }
    }

    fn update(&mut self, _car: &Car, _window: Window, _elapsed: Duration) -> WindowAction {
        if self.close_requested {
            self.close_requested = false;
            WindowAction::Close
        } else {
            WindowAction::Keep
        }
    }
}

fn main() -> ExitCode {
    let color = match std::env::var("NAC_APP_ID").as_deref() {
        Ok("win-a") => 0x20d040,
        Ok("win-b") => 0xd020c0,
        _ => 0x2080e0,
    };
    nac_app::window(ColorWindow { color, close_requested: false })
}
