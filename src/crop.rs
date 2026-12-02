use windows_sys::Win32::Foundation::{POINT, RECT};

#[derive(Clone, Copy)]
pub enum Shape {
    Rectangle,
    Square,
    Circle,
    Ellipse,
}

impl Shape {
    pub const OPTIONS: [(&str, Self); 4] = [
        ("Прямокутник", Self::Rectangle),
        ("Квадрат", Self::Square),
        ("Коло", Self::Circle),
        ("Еліпс", Self::Ellipse),
    ];

    pub fn rounded(self) -> bool {
        matches!(self, Self::Circle | Self::Ellipse)
    }

    pub fn square(self) -> bool {
        matches!(self, Self::Square | Self::Circle)
    }

    pub fn selection(self, first: POINT, last: POINT, picture: RECT) -> RECT {
        let first = POINT {
            x: first.x.clamp(picture.left, picture.right),
            y: first.y.clamp(picture.top, picture.bottom),
        };
        let mut x = last.x.clamp(picture.left, picture.right);
        let mut y = last.y.clamp(picture.top, picture.bottom);
        if self.square() {
            let side = (x - first.x).abs().min((y - first.y).abs());
            x = first.x + side * (x - first.x).signum();
            y = first.y + side * (y - first.y).signum();
        }
        RECT {
            left: first.x.min(x),
            top: first.y.min(y),
            right: first.x.max(x),
            bottom: first.y.max(y),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Region {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Region {
    pub const FULL: Self = Self {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };

    pub fn from_selection(first: POINT, last: POINT, picture: RECT, shape: Shape) -> Option<Self> {
        let selection = shape.selection(first, last, picture);
        if selection.right - selection.left < 8 || selection.bottom - selection.top < 8 {
            return None;
        }
        let x = |x| f64::from(x - picture.left) / f64::from(picture.right - picture.left);
        let y = |y| f64::from(y - picture.top) / f64::from(picture.bottom - picture.top);
        Some(Self {
            left: x(selection.left),
            top: y(selection.top),
            right: x(selection.right),
            bottom: y(selection.bottom),
        })
    }

    pub fn as_square(self, width: u16, height: u16) -> Self {
        let w = f64::from(width);
        let h = f64::from(height);
        let side = ((self.right - self.left) * w).min((self.bottom - self.top) * h);
        let x = (self.left + self.right) / 2.0;
        let y = (self.top + self.bottom) / 2.0;
        Self {
            left: x - side / (2.0 * w),
            top: y - side / (2.0 * h),
            right: x + side / (2.0 * w),
            bottom: y + side / (2.0 * h),
        }
    }

    pub fn pixels(self, width: i32, height: i32) -> RECT {
        let left = ((self.left * f64::from(width)).floor() as i32).clamp(0, width - 1);
        let top = ((self.top * f64::from(height)).floor() as i32).clamp(0, height - 1);
        RECT {
            left,
            top,
            right: ((self.right * f64::from(width)).ceil() as i32).clamp(left + 1, width),
            bottom: ((self.bottom * f64::from(height)).ceil() as i32).clamp(top + 1, height),
        }
    }

    pub fn zoom(self, point: POINT, picture: RECT, wheel: i32) -> Self {
        let width = self.right - self.left;
        let height = self.bottom - self.top;
        let x = f64::from(point.x - picture.left) / f64::from(picture.right - picture.left);
        let y = f64::from(point.y - picture.top) / f64::from(picture.bottom - picture.top);
        let factor = 1.2f64.powf(-f64::from(wheel) / 120.0);
        let factor = factor.clamp(
            (1.0 / (12.0 * width.max(height))).min(1.0),
            1.0 / width.max(height),
        );
        let new_width = (width * factor).min(1.0);
        let new_height = (height * factor).min(1.0);
        let left = (self.left + x * (width - new_width)).clamp(0.0, 1.0 - new_width);
        let top = (self.top + y * (height - new_height)).clamp(0.0, 1.0 - new_height);
        Self {
            left,
            top,
            right: left + new_width,
            bottom: top + new_height,
        }
    }
}

pub fn fit(area: RECT, source: RECT) -> RECT {
    let width = source.right - source.left;
    let height = source.bottom - source.top;
    let area_width = (area.right - area.left).max(0);
    let area_height = (area.bottom - area.top).max(0);
    let w = area_width.min(area_height * width / height);
    let h = area_height.min(area_width * height / width);
    let left = area.left + (area_width - w) / 2;
    let top = area.top + (area_height - h) / 2;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

pub fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_uses_video_coordinates_after_letterboxing_and_quality_changes() {
        let area = RECT {
            left: 0,
            top: 100,
            right: 1000,
            bottom: 700,
        };
        let picture = fit(area, Region::FULL.pixels(1280, 720));
        let region = Region::from_selection(
            POINT {
                x: 750,
                y: picture.bottom + 20,
            },
            POINT {
                x: 250,
                y: picture.top + 1,
            },
            picture,
            Shape::Rectangle,
        )
        .unwrap();
        let pixels = region.pixels(1920, 1080);
        assert_eq!(
            (pixels.left, pixels.right, pixels.bottom),
            (480, 1440, 1080)
        );
        assert!(pixels.top < 4);
        assert!(Region::from_selection(
            POINT { x: 10, y: 20 },
            POINT { x: 100, y: 50 },
            picture,
            Shape::Rectangle
        )
        .is_none());
    }

    #[test]
    fn circles_and_squares_are_square_and_ellipses_can_be_wide() {
        let view = RECT {
            left: 10,
            top: 20,
            right: 210,
            bottom: 120,
        };
        let first = POINT { x: 30, y: 30 };
        let last = POINT { x: 170, y: 90 };
        for shape in [Shape::Square, Shape::Circle] {
            let bounds = shape.selection(first, last, view);
            assert_eq!(bounds.right - bounds.left, bounds.bottom - bounds.top);
        }
        let bounds = Shape::Ellipse.selection(first, last, view);
        assert_eq!(
            (bounds.right - bounds.left, bounds.bottom - bounds.top),
            (140, 60)
        );
    }

    #[test]
    fn zoom_keeps_the_part_under_the_pointer() {
        let picture = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 500,
        };
        let point = POINT { x: 250, y: 125 };
        let zoom = Region::FULL.zoom(point, picture, 120);
        assert!((zoom.left + (zoom.right - zoom.left) * 0.25 - 0.25).abs() < 0.001);
        let restored = zoom.zoom(point, picture, -120);
        assert!(restored.left < 0.001 && restored.right > 0.999);
    }
}
