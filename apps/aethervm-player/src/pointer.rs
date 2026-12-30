//! Lets the host's mouse be a real mouse in Android, instead of a finger.
//!
//! Android only knows mice that tell how far they have moved. With its acceleration off, its
//! pointer goes equally far for each step, so AetherVM can tell where the pointer is.

use std::path::{Path, PathBuf};
use std::{fs, io};

/// Makes Android's pointer move as `steps_per_pixel` says. The speed is the slowest there is, as its
/// steps are the finest.
pub const SETUP: &str = "settings put system mouse_pointer_acceleration_enabled 0 && \
                         settings put system pointer_speed -7";

/// The file with the apps that get a mouse, beside the settings
const FILE_NAME: &str = "mouse.txt";
/// Until the user chooses: these have controls for a mouse.
const USUAL_APPS: &str = "com.roblox.client\n";

/// Where Android's pointer is.
pub struct Pointer {
    /// In Android's pixels, if known
    at: Option<(f64, f64)>,
    steps_per_pixel: f64,
}

impl Pointer {
    pub fn new(density: u32) -> Self {
        Self { at: None, steps_per_pixel: 320.0 / density as f64 }
    }

    /// Whether the pointer has to go to the corner first, to know where it is.
    pub fn is_lost(&self) -> bool {
        self.at.is_none()
    }

    /// Forgets where the pointer is.
    pub fn lose(&mut self) {
        self.at = None;
    }

    /// Steps that surely reach the top left corner of a screen of this size.
    pub fn go_to_corner(&mut self, screen: (u32, u32)) -> (i32, i32) {
        self.at = Some((0.0, 0.0));
        let steps = |length: u32| -(length as f64 * self.steps_per_pixel * 1.5) as i32;
        (steps(screen.0), steps(screen.1))
    }

    /// The steps from where the pointer is to a place on the screen.
    pub fn go_to(&mut self, place: (u32, u32), screen: (u32, u32)) -> (i32, i32) {
        let Some(at) = self.at else { return (0, 0) };
        let steps = |to: u32, from: f64| ((to as f64 - from) * self.steps_per_pixel).round() as i32;
        let steps = (steps(place.0, at.0), steps(place.1, at.1));
        self.follow(steps, screen);
        steps
    }

    /// Whether these steps would take the pointer to the left or right edge, where it stops.
    pub fn would_stop(&self, steps: (i32, i32), screen: (u32, u32)) -> bool {
        self.at.is_some_and(|at| {
            let to = at.0 + steps.0 as f64 / self.steps_per_pixel;
            steps.0 != 0 && !(1.0..screen.0 as f64 - 2.0).contains(&to)
        })
    }

    /// Notes that the pointer goes these steps, which end at the screen's edges.
    pub fn follow(&mut self, steps: (i32, i32), screen: (u32, u32)) {
        let to = |from: f64, steps: i32, length: u32| {
            (from + steps as f64 / self.steps_per_pixel).clamp(0.0, length as f64 - 1.0)
        };
        self.at = self.at.map(|at| (to(at.0, steps.0, screen.0), to(at.1, steps.1, screen.1)));
    }
}

fn file(folder: &Path) -> PathBuf {
    folder.join(FILE_NAME)
}

fn apps(folder: &Path) -> String {
    fs::read_to_string(file(folder)).unwrap_or_else(|_| USUAL_APPS.into())
}

/// Whether this app gets a mouse in the Android in `folder`.
pub fn is_wanted(folder: &Path, app: &str) -> bool {
    apps(folder).lines().any(|line| line.trim() == app)
}

/// Remembers whether this app gets a mouse.
pub fn want(folder: &Path, app: &str, wanted: bool) -> io::Result<()> {
    let mut text: String = (apps(folder).lines())
        .filter(|line| line.trim() != app)
        .map(|line| format!("{line}\n"))
        .collect();
    if wanted {
        text += &format!("{app}\n");
    }
    fs::write(file(folder), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: (u32, u32) = (1600, 900);

    #[test]
    fn pointer_follows_without_drifting_away() {
        let mut pointer = Pointer::new(240);
        assert!(pointer.is_lost());
        assert_eq!(pointer.go_to((5, 5), SCREEN), (0, 0));
        let (x, y) = pointer.go_to_corner(SCREEN);
        assert!(x as f64 * 0.75 < -1600.0 && y as f64 * 0.75 < -900.0);
        // Android's pointer goes 0.75 pixels for each step at this density.
        let mut real = (0.0, 0.0);
        for i in 0..1000 {
            let place = (i * 37 % 1600, i * 91 % 900);
            let steps = pointer.go_to(place, SCREEN);
            real.0 = (real.0 + steps.0 as f64 * 0.75).clamp(0.0, 1599.0);
            real.1 = (real.1 + steps.1 as f64 * 0.75).clamp(0.0, 899.0);
            assert!((real.0 - place.0 as f64).abs() < 0.5, "{real:?} is not {place:?}");
            assert!((real.1 - place.1 as f64).abs() < 0.5, "{real:?} is not {place:?}");
        }
    }

    #[test]
    fn edges_are_noticed() {
        let mut pointer = Pointer::new(320);
        pointer.go_to_corner(SCREEN);
        assert!(pointer.would_stop((-1, 0), SCREEN));
        pointer.go_to((1500, 450), SCREEN);
        assert!(!pointer.would_stop((90, -400), SCREEN));
        assert!(pointer.would_stop((100, 0), SCREEN));
        // Cameras cannot tilt without end anyway.
        assert!(!pointer.would_stop((0, 450), SCREEN));
    }

    #[test]
    fn apps_are_remembered() {
        let folder = std::env::temp_dir().join(format!("aethervm-mouse-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        assert!(is_wanted(&folder, "com.roblox.client"));
        assert!(!is_wanted(&folder, "com.example"));
        want(&folder, "com.example", true).unwrap();
        want(&folder, "com.roblox.client", false).unwrap();
        assert!(is_wanted(&folder, "com.example"));
        assert!(!is_wanted(&folder, "com.roblox.client"));
        fs::remove_dir_all(folder).unwrap();
    }
}
