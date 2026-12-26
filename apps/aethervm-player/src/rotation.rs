//! How Android turns its screen.

/// How far Android has turned its picture clockwise on the screen, which itself never changes.
/// The window turns it back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rotation {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Rotation {
    /// Android's own numbers.
    pub fn from_number(number: u32) -> Option<Self> {
        [Self::None, Self::Quarter, Self::Half, Self::ThreeQuarters].get(number as usize).copied()
    }

    pub fn number(self) -> u32 {
        self as u32
    }

    /// Converts between the size of Android's screen and that of the upright picture.
    pub fn turn_size<T>(self, (width, height): (T, T)) -> (T, T) {
        match self {
            Self::None | Self::Half => (width, height),
            Self::Quarter | Self::ThreeQuarters => (height, width),
        }
    }

    /// Converts a position on the upright picture to one on the screen, which has this `size`.
    pub fn to_screen(self, (x, y): (u32, u32), (width, height): (u32, u32)) -> (u32, u32) {
        match self {
            Self::None => (x, y),
            Self::Quarter => (width - 1 - y, x),
            Self::Half => (width - 1 - x, height - 1 - y),
            Self::ThreeQuarters => (y, height - 1 - x),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_map_to_the_screen() {
        let size = (720, 1280);
        // Text runs down the screen after a quarter turn, with its top to the right.
        assert_eq!(Rotation::Quarter.to_screen((0, 0), size), (719, 0));
        assert_eq!(Rotation::Quarter.to_screen((1279, 0), size), (719, 1279));
        assert_eq!(Rotation::Half.to_screen((0, 0), size), (719, 1279));
        assert_eq!(Rotation::ThreeQuarters.to_screen((0, 0), size), (0, 1279));
        assert_eq!(Rotation::ThreeQuarters.to_screen((1279, 719), size), (719, 0));
    }
}
