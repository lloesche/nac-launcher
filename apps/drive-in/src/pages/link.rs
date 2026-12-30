//! Links the unit to the account: a code to be entered on the phone.

use nac_app::{Align, Canvas, Image, Shape, TextStyle};

use super::geometry::{MIDDLE, Rect};
use super::gesture::Gesture;
use super::load::Gap;
use super::look::{self, ACCENT, PRIMARY, RULE, SECONDARY};
use super::pictures::Pictures;
use super::view::{Go, View};
use crate::plex::{Failure, Request};

const HEADLINE_BASELINE: f32 = 61.0;
const DETAIL_BASELINE: f32 = 107.0;
const CODE_CENTRE: (f32, f32) = (264.0, 238.0);
const CODE_WIDTH: f32 = 363.0;
const CODE_SIZE: f32 = 88.0;
const DIVIDER: Rect = Rect::new(450.0, 165.0, 1.0, 145.0);
/// The light margin belongs to the QR code: a camera needs it.
const QR_MARGIN: Rect = Rect::new(518.0, 156.0, 165.0, 165.0);
const QR: Rect = Rect::new(538.0, 176.0, 125.0, 125.0);
const EXPIRED_BASELINE: f32 = 229.0;
const NEW_CODE: Rect = Rect::new(282.0, 277.0, 236.0, 58.0);

/// Leads to <https://plex.tv/link> and contains nothing else.
const QR_PNG: &[u8] = include_bytes!("../../assets/link-qr.png");

pub struct Link {
    state: State,
    /// Without it, the address on the page is still enough.
    qr: Option<Image>,
}

enum State {
    Waiting,
    Code(String),
    Expired,
    Failed(Failure),
}

impl Link {
    pub fn new() -> Self {
        Self { state: State::Waiting, qr: Image::from_png(QR_PNG).ok() }
    }

    pub fn show_code(&mut self, code: String) {
        self.state = State::Code(code);
    }

    pub fn expire(&mut self) {
        self.state = State::Expired;
    }
}

impl View for Link {
    fn needs(&self) -> Option<Request> {
        matches!(self.state, State::Waiting | State::Failed(_)).then_some(Request::NewCode)
    }

    fn fail(&mut self, why: Failure) {
        self.state = State::Failed(why);
    }

    fn outdate(&mut self) {
        // A code that is still valid goes on being valid.
        if matches!(self.state, State::Expired) {
            self.state = State::Waiting;
        }
    }

    fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        let again = match self.state {
            State::Waiting | State::Code(_) => false,
            State::Expired => matches!(gesture, Gesture::Tap(at) if NEW_CODE.contains(at)),
            State::Failed(why) => look::retry_tapped(MIDDLE, Gap::Failed(why), gesture),
        };
        if again {
            self.state = State::Waiting;
        }
        None
    }

    fn draw(&self, canvas: &mut Canvas, _pictures: &Pictures) {
        canvas.text(
            "Link your account",
            (MIDDLE, HEADLINE_BASELINE),
            &look::centred(31.0, PRIMARY),
        );
        match &self.state {
            State::Waiting => look::gap(canvas, MIDDLE, Gap::Loading, ("", "")),
            State::Failed(why) => look::gap(canvas, MIDDLE, Gap::Failed(*why), ("", "")),
            State::Code(code) => {
                self.draw_address(canvas);
                self.draw_code(canvas, code);
            }
            State::Expired => {
                self.draw_address(canvas);
                let style = look::centred(38.0, ACCENT);
                canvas.text("Code expired", (MIDDLE, EXPIRED_BASELINE), &style);
                look::button(canvas, NEW_CODE, "Get a new code", true);
            }
        }
    }
}

impl Link {
    fn draw_address(&self, canvas: &mut Canvas) {
        canvas.text(
            "Open plex.tv/link on your phone and enter this code",
            (MIDDLE, DETAIL_BASELINE),
            &look::centred(23.0, SECONDARY),
        );
    }

    fn draw_code(&self, canvas: &mut Canvas, code: &str) {
        let natural = TextStyle::readout(CODE_SIZE, ACCENT);
        let size = CODE_SIZE * (CODE_WIDTH / natural.width(code)).min(1.0);
        let style = TextStyle::readout(size, ACCENT).align(Align::Center);
        canvas.text(code, CODE_CENTRE, &style);
        if let Some(qr) = &self.qr {
            look::fill(canvas, DIVIDER, RULE);
            canvas.fill(
                Shape::rectangle(QR_MARGIN.at(), QR_MARGIN.size(), 4.0),
                nac_app::Color::rgb(0xffffff),
            );
            canvas.image(qr, QR.at(), QR.size());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_qr_code_is_a_picture_of_its_size() {
        let qr = Link::new().qr.expect("a readable PNG");
        assert_eq!(qr.size(), (QR.width as u32, QR.height as u32));
    }
}
