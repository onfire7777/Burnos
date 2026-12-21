//! Rasterize the shared 0.27 orb in premultiplied BGRA for both desktops.
//! Accumulate energy in small lookup tables before entering the pixel loop.
use crate::Result;
use std::{
    f32::consts::{PI, TAU},
    path::Path,
};
type Rgb = [f32; 3];
type Pixel = [u8; 4];

#[derive(Default, Clone, Copy, Debug)]
pub struct State {
    pub muted: bool,
    pub waiting: bool,
    pub dictating: bool,
    pub speaking: bool,
    pub stopped: bool,
    pub working: bool,
    /// An active hosted role must stay visible after the panel closes.
    pub hosted: Option<&'static str>,
    pub thinking: bool,
    pub preparing: bool,
    pub error: bool,
    pub mic: f32,
    pub voice: f32,
}
#[derive(Default)]
pub struct Orb {
    phase: f32,
    spin: f32,
    input: f32,
    output: f32,
    say: f32,
    wait: f32,
    dictate: f32,
    stop: f32,
    work: f32,
    pixels: Vec<Pixel>,
}
fn mix(a: Rgb, b: Rgb, f: f32) -> Rgb {
    std::array::from_fn(|i| a[i] + f * (b[i] - a[i]))
}
fn alpha([r, g, b]: Rgb, a: f32) -> Pixel {
    [
        (b * a + 0.5) as u8,
        (g * a + 0.5) as u8,
        (r * a + 0.5) as u8,
        (a * 255. + 0.5) as u8,
    ]
}
fn blend(px: &mut Pixel, p: Pixel) {
    *px = std::array::from_fn(|i| px[i].saturating_add(p[i]))
}
fn fade(level: &mut f32, target: bool, up: f32, down: f32, frames: f32) {
    *level = (*level + if target { up } else { -down } * frames).clamp(0., 1.);
}
fn smooth(level: f32, target: f32, rise: f32, fall: f32, frames: f32) -> f32 {
    let k = if target > level { rise } else { fall };
    target + (level - target) * (1. - k).powf(frames)
}
impl Orb {
    pub fn update(&mut self, s: State, elapsed: f32) {
        let f = elapsed.clamp(0., 1.) / 0.016;
        self.phase = (self.phase + 0.018 * f) % (TAU * 1000.);
        self.input = smooth(self.input, s.mic.clamp(0., 1.), 0.55, 0.06, f);
        self.output = smooth(self.output, s.voice.clamp(0., 1.), 0.45, 0.10, f);
        fade(&mut self.say, s.speaking, 0.055, 0.045, f);
        fade(&mut self.wait, s.waiting, 0.08, 0.10, f);
        fade(&mut self.dictate, s.dictating, 0.08, 0.06, f);
        fade(&mut self.stop, s.stopped, 0.34, 0.07, f);
        fade(&mut self.work, s.working, 0.04, 0.03, f);
        self.spin += 0.018 * f * 1.8 * self.say * self.output;
    }
    fn radial(&mut self, n: usize, x: f32, y: f32, r: f32, shader: impl Fn(f32) -> Pixel) {
        let lut: [Pixel; 512] = std::array::from_fn(|i| shader((i as f32 / 511.).sqrt()));
        // Centered, additive layers share the same four quadrants. The
        // caller mirrors the accumulated quadrant before the moving lights.
        let end = if x == n as f32 * 0.5 && y == x {
            n.div_ceil(2)
        } else {
            n
        };
        let left = (x - r) as usize;
        let right = ((x + r).ceil() as usize).min(end);
        let scale = 511. / (r * r);
        for row in (y - r) as usize..((y + r).ceil() as usize).min(end) {
            let dy = (row as f32 + 0.5 - y).powi(2);
            for (i, px) in self.pixels[row * n + left..row * n + right]
                .iter_mut()
                .enumerate()
            {
                let dx = (i + left) as f32 + 0.5 - x;
                if let Some(p) = lut.get(((dx * dx + dy) * scale + 0.5) as usize) {
                    blend(px, *p)
                }
            }
        }
    }
    fn glow(&mut self, n: usize, x: f32, y: f32, r: f32, c: Rgb, a: f32) {
        self.radial(n, x, y, r, |d| {
            alpha(
                c,
                a * if d < 0.45 {
                    1. - d * 0.65 / 0.45
                } else {
                    (1. - d) * 0.35 / 0.55
                },
            )
        });
    }
    pub fn frame(&mut self, n: usize, muted: bool) -> &[Pixel] {
        assert!((1..=2048).contains(&n));
        self.pixels.resize(n * n, [0; 4]);
        self.pixels.fill([0; 4]);
        let c = n as f32 * 0.5;
        let u = c * 1.18;
        let p = self.phase;
        let pulse = 0.5 + 0.5 * (p * 1.7).sin();
        let shimmer = 0.5 + 0.5 * (p * 5.3 + 1.1).sin();
        let mic = self.input;
        let v = self.say * self.output;
        let r = u * (0.36 + 0.03 * pulse + 0.10 * mic + 0.15 * v);
        let (mut glow, mut aura) = if muted {
            ([206., 213., 223.], [148., 156., 170.])
        } else {
            (
                if mic > 0.01 {
                    [140., 232., 255.]
                } else {
                    [90., 210., 255.]
                },
                [150., 110., 255.],
            )
        };
        for (f, a, b) in [
            (self.wait, [255., 196., 104.], [236., 138., 72.]),
            (self.say, [28., 104., 255.], [78., 44., 225.]),
            (self.dictate, [96., 236., 168.], [30., 168., 150.]),
            (self.stop, [255., 84., 84.], [214., 36., 78.]),
        ] {
            glow = mix(glow, a, f);
            aura = mix(aura, b, f)
        }
        self.glow(
            n,
            c,
            c,
            u * (0.96 + 0.04 * pulse) * (1. + 0.03 * mic + 0.04 * v),
            aura,
            0.13 + 0.06 * pulse + 0.10 * mic + 0.12 * v,
        );
        self.glow(
            n,
            c,
            c,
            u * (0.78 + 0.06 * pulse) * (1. + 0.06 * mic + 0.08 * v),
            glow,
            0.24 + 0.10 * pulse + 0.18 * mic + 0.24 * v,
        );
        self.glow(n, c, c, 1.9 * r, glow, 0.30 + 0.12 * shimmer + 0.30 * v);
        let center = mix(
            mix([255.; 3], [214., 234., 255.], self.say),
            [255., 228., 224.],
            self.stop,
        );
        let mid = mix(
            mix([235., 246., 255.], [150., 200., 255.], self.say),
            [255., 168., 162.],
            self.stop,
        );
        let stops = [
            (0., alpha(center, 1.)),
            (0.35, alpha(mid, (235. + 5. * self.say) / 255.)),
            (0.75, alpha(glow, 150. / 255.)),
            (1., [0; 4]),
        ];
        let core = |d: f32| {
            let i = if d <= 0.35 {
                0
            } else if d <= 0.75 {
                1
            } else {
                2
            };
            let (x, a) = stops[i];
            let (y, b) = stops[i + 1];
            let t = (d - x) / (y - x);
            std::array::from_fn(|j| (a[j] as f32 * (1. - t) + b[j] as f32 * t).round() as u8)
        };
        if mic <= 0.01 {
            self.radial(n, c, c, r, core);
        }
        for y in 0..n.div_ceil(2) {
            let row = &mut self.pixels[y * n..(y + 1) * n];
            let (left, right) = row.split_at_mut(n.div_ceil(2));
            for (l, r) in left.iter().zip(right.iter_mut().rev()) {
                *r = *l
            }
        }
        for y in 0..n / 2 {
            self.pixels.copy_within(y * n..(y + 1) * n, (n - 1 - y) * n);
        }
        for i in 0..5 {
            let j = i as f32;
            let angle = (p + self.spin) * (0.6 + 0.12 * j) + TAU * j / 5.;
            let d = u * (0.30 + 0.05 * (p * 1.3 + j).sin() + 0.12 * mic);
            self.glow(
                n,
                c + d * angle.cos(),
                c + d * angle.sin() * 0.55,
                u * (0.22 + 0.04 * (p * 2.1 + j * 0.7).sin()),
                if i % 2 == 0 { glow } else { aura },
                0.13 + 0.05 * shimmer,
            );
        }
        if mic > 0.01 {
            // Intersect the original 3/5/7-lobe path with the fading core.
            let mut path = [(0., 0.); 128];
            for (i, pt) in path.iter_mut().enumerate() {
                let a = TAU * i as f32 / 128.;
                let rr = r
                    * (1.
                        + mic
                            * 0.55
                            * (0.45 * (3. * a + p * 2.2).sin()
                                + 0.30 * (5. * a - p * 1.7).sin()
                                + 0.20 * (7. * a + p * 3.1).sin()));
                *pt = (c + rr * a.cos(), c + rr * a.sin());
            }
            for row in (c - r) as usize..((c + r).ceil() as usize).min(n) {
                let y = row as f32 + 0.5;
                let mut xs = [0f32; 128];
                let mut count = 0;
                let mut prev = path[127];
                for &(x1, y1) in &path {
                    let (x0, y0) = prev;
                    if (y0 > y) != (y1 > y) {
                        xs[count] = x0 + (x1 - x0) * (y - y0) / (y1 - y0);
                        count += 1;
                    }
                    prev = (x1, y1);
                }
                xs[..count].sort_unstable_by(f32::total_cmp);
                for pair in xs[..count].as_chunks::<2>().0 {
                    for x in pair[0].round() as usize..(pair[1].round() as usize).min(n) {
                        let d = ((x as f32 + 0.5 - c).powi(2) + (y - c).powi(2)).sqrt() / r;
                        if d <= 1. {
                            blend(&mut self.pixels[row * n + x], core(d));
                        }
                    }
                }
            }
        }
        self.radial(
            n,
            c + r * (-0.32 + 0.1 * (p * 0.9).sin()),
            c + r * (-0.34 + 0.1 * (p * 0.7).cos()),
            0.55 * r,
            |d| alpha([255.; 3], (1. - d) * 170. / 255.),
        );
        if v > 0.01 || self.work > 0.01 {
            for (i, px) in self.pixels.iter_mut().enumerate() {
                let x = (i % n) as f32 + 0.5 - c;
                let y = (i / n) as f32 + 0.5 - c;
                let d2 = x * x + y * y;
                if d2 < (0.44 * u).powi(2) || d2 > (0.88 * c).powi(2) {
                    continue;
                }
                let d = d2.sqrt();
                let gap = (d - u * (0.5 + 0.05 * v)).abs();
                if v > 0.01 && gap < u * 0.05 {
                    blend(
                        px,
                        alpha(
                            [38., 140., 255.],
                            v * if gap < u * 0.0175 { 0.38 } else { 0.10 },
                        ),
                    );
                }
                if self.work > 0.01 && (d - c * 0.86).abs() < c / 80. {
                    let arc =
                        (y.atan2(x) - p * 135f32.to_radians()).rem_euclid(PI) < 50f32.to_radians();
                    let a = if arc { 0.80 } else { 0.10 } * self.work;
                    *px = px.map(|b| (b as f32 * (1. - a)).round() as u8);
                    blend(
                        px,
                        alpha(
                            if arc {
                                [200., 235., 255.]
                            } else {
                                [120., 190., 255.]
                            },
                            a,
                        ),
                    );
                }
            }
        }
        &self.pixels
    }
}
pub fn png(path: &Path, n: usize, frames: &[Vec<Pixel>]) -> Result<()> {
    let mut data = Vec::new();
    for y in 0..n {
        for frame in frames {
            for &[b, g, r, a] in &frame[y * n..y * n + n] {
                let plain = |v: u8| {
                    if a == 0 {
                        0
                    } else {
                        (v as u32 * 255 / a as u32).min(255) as u8
                    }
                };
                data.extend([plain(r), plain(g), plain(b), a]);
            }
        }
    }
    let file = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(file, (n * frames.len()) as u32, n as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&data)?;
    Ok(())
}
pub fn preview(path: &Path) -> Result<()> {
    let n = 210;
    let states = [
        State::default(),
        State {
            mic: 0.8,
            ..State::default()
        },
        State {
            speaking: true,
            voice: 0.9,
            ..State::default()
        },
        State {
            dictating: true,
            ..State::default()
        },
        State {
            waiting: true,
            ..State::default()
        },
        State {
            muted: true,
            ..State::default()
        },
        State {
            stopped: true,
            ..State::default()
        },
        State {
            working: true,
            ..State::default()
        },
    ];
    let frames = states
        .iter()
        .map(|&s| {
            let mut o = Orb::default();
            o.update(s, 0.95);
            o.frame(n, s.muted).to_vec()
        })
        .collect::<Vec<_>>();
    png(path, n, &frames)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn premultiplied_and_paint_has_no_side_effects() {
        let mut o = Orb::default();
        o.update(
            State {
                working: true,
                mic: 0.8,
                ..State::default()
            },
            0.8,
        );
        let f = o.frame(210, false).to_vec();
        assert_eq!(f[0], [0; 4]);
        assert_eq!(f[105 * 210 + 105][3], 255);
        assert!(f.iter().all(|p| p[..3].iter().all(|v| *v <= p[3])));
        assert_eq!(f, o.frame(210, false));
    }
    #[test]
    fn stop_outranks_other_states() {
        let mut o = Orb::default();
        o.update(
            State {
                stopped: true,
                waiting: true,
                dictating: true,
                ..State::default()
            },
            1.,
        );
        let p = o.frame(210, false)[105 * 210 + 153];
        assert!(p[2] > p[0] + 50);
    }
}
