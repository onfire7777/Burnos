//! Voice addressing for canvases and controls without accessible names.
//! Inspired by OpenSkyDrive's named grid. Divide the actual front window,
//! using its native coordinates and no screenshots or global mouse state.
use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub area: Bounds,
    pub pid: i32,
    pub depth: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Double,
}
impl Button {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Left => "Click",
            Self::Right => "Right click",
            Self::Double => "Double click",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub(crate) window: Bounds,
    pub(crate) cell: usize,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) button: Button,
}
impl Bounds {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x..self.x.saturating_add(self.w)).contains(&x)
            && (self.y..self.y.saturating_add(self.h)).contains(&y)
    }
    pub(crate) fn center(self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
    // Assign remainders consistently to ensure the cells exactly tile a
    // display even with odd dimensions or a negative display origin.
    pub(crate) fn cell(self, n: usize) -> Option<Self> {
        if !(1..=9).contains(&n) {
            return None;
        }
        let col = (n as i32 - 1) % 3;
        let row = (n as i32 - 1) / 3;
        let (x, y) = (col * self.w / 3, row * self.h / 3);
        Bounds::checked(
            self.x + x,
            self.y + y,
            (col + 1) * self.w / 3 - x,
            (row + 1) * self.h / 3 - y,
        )
    }
}
pub(super) struct Navigation {
    target: Target,
    window: Bounds,
    levels: Vec<Bounds>,
    created: Instant,
}

const EXPIRED: &str = "The grid changed or expired. Say show grid again.";

impl Desktop {
    pub fn show_grid(&mut self) -> Result<Grid> {
        self.invalidate_list();
        let target = self.available()?;
        let area = self.backend.window_bounds(&target)?;
        if area.w < 72 || area.h < 72 || area.w > 16384 || area.h > 16384 {
            return Err("Choose a regular application window first.".into());
        }
        let pid = target.pid;
        self.grid = Some(Navigation {
            target,
            window: area,
            levels: vec![area],
            created: Instant::now(),
        });
        Ok(Grid {
            area,
            pid,
            depth: 1,
        })
    }

    fn current_grid(&mut self) -> Result<&mut Navigation> {
        let valid = if let Some(grid) = &self.grid {
            grid.created.elapsed() < Duration::from_secs(25)
                && self.backend.focus().ok().as_ref() == Some(&grid.target)
                && self.backend.window_bounds(&grid.target).ok() == Some(grid.window)
        } else {
            false
        };
        if !valid {
            self.grid = None;
            return Err(EXPIRED.into());
        }
        self.grid.as_mut().ok_or_else(|| EXPIRED.into())
    }

    pub fn navigate_grid(&mut self, choice: Option<usize>) -> Result<Grid> {
        let grid = self.current_grid()?;
        if let Some(n) = choice {
            let cell = grid
                .levels
                .last()
                .and_then(|area| area.cell(n))
                .ok_or("Choose a number from one to nine.")?;
            if grid.levels.len() >= 5 || cell.w < 54 || cell.h < 54 {
                return Err("That's the closest view. Say click square and a number.".into());
            }
            grid.levels.push(cell);
        } else if grid.levels.len() > 1 {
            grid.levels.pop();
        }
        grid.created = Instant::now();
        Ok(Grid {
            area: *grid.levels.last().ok_or(EXPIRED)?,
            pid: grid.target.pid,
            depth: grid.levels.len(),
        })
    }

    pub fn grid_click(&mut self, cell: usize, button: Button) -> Result<Proposal> {
        let grid = self.current_grid()?;
        let target = grid.target.clone();
        let (x, y) = grid
            .levels
            .last()
            .and_then(|area| area.cell(cell))
            .ok_or("Choose a square from one to nine.")?
            .center();
        let point = Point {
            window: grid.window,
            cell,
            x,
            y,
            button,
        };
        self.invalidate_list();
        self.backend.pin_point(&target, point)?;
        Ok(Proposal {
            target,
            command: Command::Point(point),
            selected: None,
            observed_labels: None,
            generation: self.generation,
        })
    }

    pub(crate) fn hide_grid(&mut self) {
        self.grid = None;
    }
    pub(crate) fn has_grid(&self) -> bool {
        self.grid.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};
    struct Window(Rc<Cell<Bounds>>, Rc<Cell<u32>>);
    impl Backend for Window {
        fn focus(&mut self) -> Result<Target> {
            Ok(Target {
                pid: 24,
                window: "Sketch".into(),
                focus: "canvas".into(),
                editable: false,
                secure: false,
            })
        }
        fn window_bounds(&mut self, _: &Target) -> Result<Bounds> {
            Ok(self.0.get())
        }
        fn pin_point(&mut self, _: &Target, p: Point) -> Result<()> {
            assert!(self.0.get().contains(p.x, p.y));
            Ok(())
        }
        fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn dispatch(&mut self, p: &Proposal) -> Result<String> {
            assert!(matches!(
                p.command,
                Command::Point(Point {
                    button: Button::Left,
                    ..
                })
            ));
            self.1.set(self.1.get() + 1);
            Ok("Clicked.".into())
        }
    }

    #[test]
    fn odd_sized_window_nested_grid_rejects_moves_and_replays() -> Result<()> {
        let rect = Rc::new(Cell::new(Bounds::checked(-850, 55, 801, 602).unwrap()));
        let used = Rc::new(Cell::new(0));
        let mut d = Desktop::new(Window(rect.clone(), used.clone()), false);
        let full = d.show_grid()?;
        assert_eq!(
            full.area.cell(9).unwrap().x + full.area.cell(9).unwrap().w,
            -49
        );
        let part = d.navigate_grid(Some(4))?;
        assert_eq!(part.area, full.area.cell(4).unwrap());
        assert_eq!(d.navigate_grid(None)?, full);
        let p = d.grid_click(8, Button::Left)?;
        assert!(p.needs_review() && used.get() == 0);
        d.perform(&p)?;
        assert!(d.perform(&p).is_err());
        d.show_grid()?;
        rect.set(Bounds { x: 0, ..rect.get() });
        assert!(d.grid_click(4, Button::Left).is_err());
        assert_eq!(used.get(), 1);
        Ok(())
    }
}
