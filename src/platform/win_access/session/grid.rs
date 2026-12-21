//! Match both the accessibility node and the concrete Win32 child that
//! would receive the click. Never inject global mouse state.
use super::*;
use crate::desktop::{Bounds, Point};
use windows_sys::Win32::Foundation::HWND as NativeWindow;

pub(super) struct Hit {
    point: Point,
    node: Node,
    rect: Bounds,
    role: UIA_CONTROLTYPE_ID,
    handle: NativeWindow,
    offset: isize,
}

fn area(element: &Node) -> Result<Bounds> {
    // SAFETY: all references live on their owning MTA thread.
    let r = unsafe { element.CurrentBoundingRectangle()? };
    Bounds::checked(
        r.left,
        r.top,
        r.right.checked_sub(r.left).ok_or(CHANGED)?,
        r.bottom.checked_sub(r.top).ok_or(CHANGED)?,
    )
    .ok_or_else(|| CHANGED.into())
}

impl Session {
    pub fn window_bounds(&self, t: &Target, ticket: &Ticket) -> Result<Bounds> {
        self.verify(t, ticket)?;
        area(&self.bound(t)?.window)
    }
    fn hit(&self, t: &Target, point: Point, ticket: &Ticket) -> Result<Hit> {
        let b = self.bound(t)?;
        if self.window_bounds(t, ticket)? != point.window
            || !point.window.contains(point.x, point.y)
        {
            return Err(CHANGED.into());
        }
        // SAFETY: UIA returns an independently retained node. Check its
        // ownership and protected ancestors before doing anything with it.
        unsafe {
            let node = self.ui.ElementFromPoint(POINT {
                x: point.x,
                y: point.y,
            })?;
            if self.path(&node, &b.window, t.pid, ticket)?.1
                || self.same(&node, &b.window)?
                || !node.CurrentIsEnabled()?.as_bool()
                || node.CurrentIsOffscreen()?.as_bool()
            {
                return Err(CHANGED.into());
            }
            let role = node.CurrentControlType()?;
            let rect = area(&node)?;
            if !rect.contains(point.x, point.y) {
                return Err(CHANGED.into());
            }
            let (handle, offset) = b.os.hit(point)?;
            Ok(Hit {
                point,
                node,
                rect,
                role,
                handle,
                offset,
            })
        }
    }
    pub fn pin_point(&mut self, t: &Target, point: Point, ticket: &Ticket) -> Result<()> {
        self.pinned = None;
        self.pinned = Some(self.hit(t, point, ticket)?);
        Ok(())
    }
    pub(super) fn click_at(&self, t: &Target, point: Point, ticket: &Ticket) -> Result<String> {
        let previous = self.pinned.as_ref().ok_or(STALE)?;
        let next = self.hit(t, point, ticket)?;
        if previous.point != point
            || previous.handle != next.handle
            || previous.rect != next.rect
            || previous.role != next.role
            || previous.offset != next.offset
            || !self.same(&previous.node, &next.node)?
        {
            return Err(STALE.into());
        }
        self.verify(t, ticket)?;
        self.bound(t)?
            .os
            .click_at(point, next.handle, next.offset, ticket)
    }
}
