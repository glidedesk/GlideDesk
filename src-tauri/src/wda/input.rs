// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Gesture builder for WDA input: swipe, scroll, and direction helpers.

use crate::wda::protocol::{WdaAction, WdaOrientation};

/// Swipe direction helper.
#[derive(Debug, Clone, Copy)]
pub enum SwipeDirection {
    Up,
    Down,
    Left,
    Right,
}

impl SwipeDirection {
    pub fn from_fraction(
        &self,
        width: f64,
        height: f64,
        length_frac: f64,
        pos_frac: f64,
    ) -> (f64, f64, f64, f64) {
        let ((from_x, from_y), (to_x, to_y)) = match self {
            SwipeDirection::Up => (
                (width * pos_frac, height * (1.0 - length_frac / 2.0)),
                (width * pos_frac, height * length_frac / 2.0),
            ),
            SwipeDirection::Down => (
                (width * pos_frac, height * length_frac / 2.0),
                (width * pos_frac, height * (1.0 - length_frac / 2.0)),
            ),
            SwipeDirection::Left => (
                (width * (1.0 - length_frac / 2.0), height * pos_frac),
                (width * length_frac / 2.0, height * pos_frac),
            ),
            SwipeDirection::Right => (
                (width * length_frac / 2.0, height * pos_frac),
                (width * (1.0 - length_frac / 2.0), height * pos_frac),
            ),
        };
        (from_x, from_y, to_x, to_y)
    }
}

#[derive(Debug, Clone)]
pub struct GestureBuilder {
    pub width: f64,
    pub height: f64,
    pub duration_secs: f64,
    pub direction: SwipeDirection,
    pub length_fraction: f64,
    pub position_fraction: f64,
}

impl Default for GestureBuilder {
    fn default() -> Self {
        Self {
            width: 375.0,
            height: 812.0,
            duration_secs: 0.4,
            direction: SwipeDirection::Up,
            length_fraction: 0.5,
            position_fraction: 0.5,
        }
    }
}

impl GestureBuilder {
    pub fn new() -> Self { Self::default() }

    pub fn with_screen(mut self, width: f64, height: f64) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    pub fn with_duration(mut self, secs: f64) -> Self {
        self.duration_secs = secs.max(0.05);
        self
    }

    pub fn with_direction(mut self, dir: SwipeDirection) -> Self {
        self.direction = dir;
        self
    }

    pub fn with_length(mut self, frac: f64) -> Self {
        self.length_fraction = frac.clamp(0.1, 0.9);
        self
    }

    pub fn with_position(mut self, frac: f64) -> Self {
        self.position_fraction = frac.clamp(0.0, 1.0);
        self
    }

    pub fn build_swipe(&self) -> (f64, f64, f64, f64, f64) {
        let (from_x, from_y, to_x, to_y) = self.direction.from_fraction(
            self.width, self.height, self.length_fraction, self.position_fraction,
        );
        (from_x, from_y, to_x, to_y, self.duration_secs)
    }

    pub fn build_action(&self) -> WdaAction {
        let (fx, fy, tx, ty, dur) = self.build_swipe();
        WdaAction::swipe(fx, fy, tx, ty, dur)
    }
}

impl Default for SwipeDirection {
    fn default() -> Self { SwipeDirection::Up }
}
