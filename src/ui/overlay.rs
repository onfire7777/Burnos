//! Click-through captions and numbered guides. Adapted from the OpenSkyDrive
//! caption, reply_mode and scene modules at 4c9cf94. MIT, see
//! packaging/source-licenses/OpenSkyDrive.txt. The original orb remains
//! independent. All layout, glyphs and placement are shared across platforms.
use super::*;
use crate::{
    desktop::{Bounds, Marker},
    store::Presentation,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) enum Overlay {
    #[default]
    Hidden,
    Caption(String),
    Numbers {
        at: Instant,
        labels: Vec<Marker>,
    },
}

impl Overlay {
    pub fn from_reply(
        r: &Reply,
        mode: Presentation,
        desktop: &mut crate::desktop::Desktop,
    ) -> Self {
        if let View::Controls(page) = &r.view {
            let labels = desktop.markers(page);
            if !labels.is_empty() {
                return Self::Numbers {
                    at: Instant::now(),
                    labels,
                };
            }
        }
        if mode != Presentation::Orb
            && r.card == Card::Caption
            && !r.text.trim().is_empty()
            && (!r.spoken.is_empty() || matches!(r.delivery, crate::speaker::Delivery::Finish(..)))
            && matches!(r.view, View::Standard | View::Page { .. })
        {
            return Self::Caption(r.text.clone());
        }
        Self::Hidden
    }
    pub fn stale(&self, front: impl FnOnce(i32) -> bool) -> bool {
        matches!(self,Self::Numbers{at,labels} if at.elapsed()>Duration::from_secs(8) ||
            labels.first().is_none_or(|m|!front(m.pid)))
    }
    pub fn paint(&self, painter: &Painter, screen: Bounds, scale: f32) -> Vec<Label> {
        match self {
            Overlay::Hidden => vec![],
            Overlay::Caption(text) => vec![caption(painter.face, text, screen, scale)],
            Overlay::Numbers { labels, .. } => labels
                .iter()
                .take(4)
                .map(|m| marker(painter.face, m, scale))
                .collect(),
        }
    }
}

pub(crate) struct Label {
    pub x: i32,
    pub y: i32,
    pub image: Surface,
}

// AX reports logical points. UI Automation reports physical screen pixels.
fn units(scale: f32) -> f32 {
    if cfg!(windows) { scale } else { 1.0 }
}

fn surface(w: f32, h: f32, scale: f32) -> Surface {
    Surface::new(
        (w * scale).ceil() as usize,
        (h * scale).ceil() as usize,
        scale,
    )
}

fn caption(face: &Font, text: &str, screen: Bounds, scale: f32) -> Label {
    const SIZE: f32 = 20.;
    let unit = units(scale);
    let max = (screen.w as f32 / unit - 98.).clamp(160., 740.);
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut lines = wrap(face, &cleaned, SIZE, max);
    if lines.len() > 6 {
        lines.truncate(6);
        if let Some(last) = lines.last_mut() {
            *last = super::panels::fit(face, &format!("{last}…"), SIZE, max);
        }
    }
    let w = lines
        .iter()
        .map(|s| width(face, s, SIZE))
        .fold(56.0f32, f32::max)
        .ceil()
        + 48.;
    let h = lines.len() as f32 * 27. + 28.;
    let mut image = surface(w, h, scale);
    image.rect([0., 0., w, h], 20., [57, 73, 99], 206);
    image.rect([1., 1., w - 2., h - 2.], 19., [9, 16, 30], 246);
    image.rect([w * 0.5 - 14., 5., 28., 2.], 1., ICE, 195);
    for (i, s) in lines.iter().enumerate() {
        draw(
            face,
            &mut image,
            s,
            [(w - width(face, s, SIZE)) / 2., 34. + 27. * i as f32],
            SIZE,
            WHITE,
        );
    }
    Label {
        x: screen.x + (screen.w - (w * unit).round() as i32) / 2,
        y: screen.y + ((screen.h as f32 * 0.88 - h * unit).max(0.)) as i32,
        image,
    }
}

fn marker(face: &Font, m: &Marker, scale: f32) -> Label {
    let b = m.bounds;
    let unit = units(scale);
    let tag = m.number.to_string();
    let tw = width(face, &tag, 15.);
    let diameter = (tw + 14.).ceil().max(26.);
    let width = (b.w as f32 / unit + 8.).clamp(14., 450.);
    let height = (b.h as f32 / unit + 8.).clamp(14., 185.);
    let pad = diameter * 0.5;
    let w = width + pad + 4.;
    let h = height + pad + 4.;
    let mut image = surface(w.max(diameter + 4.), h.max(diameter + 4.), scale);
    // Bounded surfaces even when a broken accessibility provider reports
    // a rectangle as large as the display. Mark the upper-left portion.
    image.rect(
        [pad - 1., pad - 1., width + 2., height + 2.],
        9.,
        [7, 24, 46],
        207,
    );
    image.rect([pad, pad, width, height], 8., ICE, 245);
    let (left, top, right, bottom) = (
        image.px(pad + 2.),
        image.px(pad + 2.),
        image.px(pad + width - 2.),
        image.px(pad + height - 2.),
    );
    for y in top..bottom {
        let dy = ((y - top) as f32).min((bottom - y - 1) as f32) / scale;
        let cut = (6. - (36. - (6. - dy.min(6.)).powi(2)).sqrt()).max(0.);
        let inset = image.px(cut);
        for x in left + inset..right.saturating_sub(inset) {
            image.pixels[y * image.w + x] = [27, 24, 12, 28];
        }
    }
    image.rect(
        [0., 0., diameter + 3., diameter + 3.],
        pad + 2.,
        [9, 15, 32],
        255,
    );
    image.rect([1.5, 1.5, diameter, diameter], pad, ICE, 255);
    draw(
        face,
        &mut image,
        &tag,
        [pad + 1.5 - tw / 2., pad + 7.],
        15.,
        [8, 24, 44],
    );
    Label {
        x: b.x - ((pad + 4.) * unit).round() as i32,
        y: b.y - ((pad + 4.) * unit).round() as i32,
        image,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guides_and_captions_are_scaled_transparent_and_bounded() -> Result<()> {
        let face = font(false)?;
        let screen = Bounds::checked(0, 0, 1440, 900).unwrap();
        let mut m = Marker {
            number: 3,
            pid: 7,
            bounds: Bounds::checked(280, 210, 122, 32).unwrap(),
        };
        for scale in [1., 1.25, 2., 3.] {
            for dim in [1, 32, 4096] {
                m.bounds.h = dim;
                m.bounds.w = dim;
                let im = marker(face, &m, scale).image;
                assert!(im.w <= 1500 && im.h <= 680);
                assert!(
                    im.pixels
                        .iter()
                        .all(|p| p.iter().take(3).all(|c| *c <= p[3]))
                );
            }
        }
        let note = caption(
            face,
            "There are two matching controls. Say “Click control three” to choose Save.",
            screen,
            2.,
        );
        assert!(note.x > 0 && note.y > 0);
        if let Some(path) = std::env::var_os("BURNOS_GUIDE_PREVIEW") {
            let path = std::path::PathBuf::from(path);
            note.image.write(&path.join("subtitle.png"))?;
            m.bounds = Bounds::checked(280, 210, 122, 32).unwrap();
            marker(face, &m, 2.).image.write(&path.join("guide.png"))?;
        }
        Ok(())
    }
}
