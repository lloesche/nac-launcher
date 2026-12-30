//! The icons: plain strokes in a box of 32 pixels around their middle.

use nac_app::{Canvas, Color, Point, Shape};

const LINE: f32 = 2.2;

#[derive(Clone, Copy, Debug)]
pub enum Icon {
    Films,
    Series,
    Settings,
    AllApps,
    Back,
    Server,
    /// Where a picture is missing.
    Picture,
    /// Larger than the others: 56 pixels.
    NoConnection,
}

impl Icon {
    pub fn draw(self, canvas: &mut Canvas, centre: Point, color: Color) {
        canvas.place(centre, 0.0, |canvas| match self {
            Self::Films => clapperboard(canvas, color),
            Self::Series => screen(canvas, color),
            Self::Settings => gear(canvas, color),
            Self::AllApps => four_squares(canvas, color),
            Self::Back => arrow(canvas, color),
            Self::Server => server(canvas, color),
            Self::Picture => picture(canvas, color),
            Self::NoConnection => no_connection(canvas, color),
        });
    }
}

fn clapperboard(canvas: &mut Canvas, color: Color) {
    canvas.stroke(Shape::rectangle((-13.0, -3.0), (26.0, 15.0), 1.5), LINE, color);
    canvas.stroke(
        Shape::polygon(&[(-13.0, -4.0), (-14.0, -9.0), (12.0, -13.0), (13.0, -8.0)]),
        LINE,
        color,
    );
    for x in [-7.0, 0.0, 7.0] {
        let y = -10.0 - 0.15 * x;
        canvas.stroke(Shape::line(&[(x - 1.5, y - 1.0), (x + 1.5, y + 3.5)]), LINE, color);
    }
}

fn screen(canvas: &mut Canvas, color: Color) {
    canvas.stroke(Shape::rectangle((-13.5, -11.0), (27.0, 18.0), 3.0), LINE, color);
    canvas.stroke(Shape::line(&[(-6.0, 12.0), (6.0, 12.0)]), LINE, color);
}

fn gear(canvas: &mut Canvas, color: Color) {
    canvas.stroke(Shape::circle((0.0, 0.0), 8.5), LINE, color);
    canvas.stroke(Shape::circle((0.0, 0.0), 3.5), LINE, color);
    for tooth in 0..8 {
        canvas.place((0.0, 0.0), tooth as f32 * 45.0, |canvas| {
            canvas.stroke(Shape::line(&[(10.0, 0.0), (12.0, 0.0)]), 4.0, color);
        });
    }
}

fn four_squares(canvas: &mut Canvas, color: Color) {
    for x in [-11.5, 2.5] {
        for y in [-11.5, 2.5] {
            canvas.stroke(Shape::rectangle((x, y), (9.0, 9.0), 2.0), LINE, color);
        }
    }
}

fn arrow(canvas: &mut Canvas, color: Color) {
    canvas.stroke(Shape::line(&[(13.0, 0.0), (-13.0, 0.0)]), 2.5, color);
    canvas.stroke(Shape::line(&[(-2.0, -11.0), (-13.0, 0.0), (-2.0, 11.0)]), 2.5, color);
}

fn server(canvas: &mut Canvas, color: Color) {
    for y in [-11.5, 2.5] {
        canvas.stroke(Shape::rectangle((-12.0, y), (24.0, 9.0), 2.0), LINE, color);
        canvas.fill(Shape::circle((-7.0, y + 4.5), 1.6), color);
    }
}

fn picture(canvas: &mut Canvas, color: Color) {
    canvas.stroke(Shape::rectangle((-14.0, -11.5), (28.0, 23.0), 3.0), LINE, color);
    canvas.stroke(Shape::circle((-6.0, -4.5), 2.5), LINE, color);
    canvas.stroke(
        Shape::line(&[(-12.0, 8.0), (-5.0, 2.0), (-1.0, 5.0), (5.0, -2.0), (12.0, 5.0)]),
        LINE,
        color,
    );
}

fn no_connection(canvas: &mut Canvas, color: Color) {
    const FOOT: Point = (0.0, 16.0);
    canvas.fill(Shape::circle(FOOT, 4.5), color);
    for radius in [17.0, 33.0] {
        canvas.stroke(Shape::arc(FOOT, radius, 225.0, 90.0), 5.0, color);
    }
    canvas.stroke(Shape::line(&[(-26.0, -26.0), (27.0, 27.0)]), 5.0, color);
}
