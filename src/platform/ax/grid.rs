//! Only explicitly approved grid commands can send a point event.
#![forbid(unsafe_code)]
use super::{AxClock, AxError as E, AxProvider, Native, Result};
use crate::desktop::{Backend, Bounds, Point, Target};

#[derive(PartialEq)]
pub(super) struct Hit<H> {
    at: Point,
    element: H,
    bounds: Bounds,
    role: String,
    name: Option<String>,
}
impl<P: AxProvider, C: AxClock> Native<P, C> {
    pub(super) fn hit(&mut self, t: &Target, p: Point) -> Result<Hit<P::Element>> {
        if !p.window.contains(p.x, p.y) || self.window_bounds(t)? != p.window {
            return Err(E::stale().into());
        }
        let system = self
            .provider()
            .system_wide()
            .map_err(|s| E::read("system", s))?;
        self.ax.timeout(&system, self.ax.limits.read_timeout)?;
        let element = self
            .provider()
            .element_at_position(&system, p.x as f32, p.y as f32)
            .map_err(|s| E::read("hit test", s))?;
        let w = &self.active.as_ref().ok_or_else(E::stale)?.window;
        let (role, name) = self.ax.hit_identity(&element, w)?;
        let bounds = self
            .ax
            .bounds(&element)?
            .filter(|b| b.contains(p.x, p.y))
            .ok_or_else(E::stale)?;
        Ok(Hit {
            at: p,
            element,
            bounds,
            role,
            name,
        })
    }
    pub(super) fn click_at(
        &mut self,
        t: &Target,
        p: Point,
        previous: Hit<P::Element>,
    ) -> Result<String> {
        if previous != self.hit(t, p)? || self.focus()? != *t {
            return Err(E::stale().into());
        }
        self.provider()
            .post_mouse_click(t.pid, p.x, p.y, p.button)
            .map_err(|s| E::read("point", s))?;
        Ok("Sent the click to the selected window.".into())
    }
}
