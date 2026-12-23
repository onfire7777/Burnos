//! Native layers share this premultiplied BGRA surface. The model can provide
//! content, never HTML, view code, approval controls, or custom event handlers.
use crate::{
    Result,
    harness::{Card, Reply, View},
    orb::{Orb, State},
    store::Profile,
};
use fontdue::{Font, FontSettings};
use std::path::{Path, PathBuf};

pub type Pixel = [u8; 4];
pub(crate) mod overlay;
mod panels;
type Rgb = [u8; 3];
const WHITE: Rgb = [244, 248, 255];
const DIM: Rgb = [177, 192, 213];
const ICE: Rgb = [133, 225, 255];
const AMBER: Rgb = [255, 201, 114];

#[derive(Default, Clone)]
pub struct Surface {
    pub w: usize,
    pub h: usize,
    pub scale: f32,
    pub pixels: Vec<Pixel>,
    // Upper rows do not change while the lower orb animates.
    pub(crate) stationary: usize,
    pub(crate) revision: u64,
}
impl Surface {
    fn new(w: usize, h: usize, scale: f32) -> Self {
        Self {
            w,
            h,
            scale,
            pixels: vec![[0; 4]; w * h],
            stationary: 0,
            revision: 0,
        }
    }
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn orb_square<'a>(&'a self, buffer: &'a mut Vec<Pixel>) -> &'a [Pixel] {
        let n = self.h - self.stationary;
        let band = &self.pixels[self.w * self.stationary..];
        if n == self.w {
            return band;
        }
        let x = (self.w - n) / 2;
        buffer.clear();
        buffer.reserve(n * n);
        for row in band.chunks_exact(self.w) {
            buffer.extend_from_slice(&row[x..x + n])
        }
        buffer
    }
    fn px(&self, v: f32) -> usize {
        (v * self.scale).round() as usize
    }
    fn put(&mut self, x: usize, y: usize, rgb: Rgb, a: u8) {
        if x >= self.w || y >= self.h {
            return;
        }
        let p = &mut self.pixels[y * self.w + x];
        let opacity = a as u32;
        let top = [rgb[2], rgb[1], rgb[0], 255];
        for i in 0..4 {
            p[i] = ((top[i] as u32 * opacity + p[i] as u32 * (255 - opacity) + 127) / 255) as u8;
        }
    }
    fn rect(&mut self, [x, y, w, h]: [f32; 4], r: f32, c: Rgb, a: u8) {
        let scale = self.scale;
        let (w, h) = (w * scale, h * scale);
        let r = (r * scale).min(w / 2.).min(h / 2.);
        let (left, top) = (self.px(x), self.px(y));
        for j in 0..h.ceil() as usize {
            let dy = ((j as f32 + 0.5 - h * 0.5).abs() - (h * 0.5 - r)).max(0.);
            for i in 0..w.ceil() as usize {
                let dx = ((i as f32 + 0.5 - w * 0.5).abs() - (w * 0.5 - r)).max(0.);
                let alpha = (r + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0., 1.);
                self.put(left + i, top + j, c, (alpha * a as f32) as u8)
            }
        }
    }
    fn blit(&mut self, pixels: &[Pixel], w: usize, x: usize, y: usize) {
        for (j, row) in pixels.chunks_exact(w).enumerate() {
            let start = (j + y) * self.w + x;
            self.pixels[start..start + w].copy_from_slice(row)
        }
    }
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut data = Vec::with_capacity(self.pixels.len() * 4);
        for &[b, g, r, a] in &self.pixels {
            let unpremultiply = |v: u8| {
                if a == 0 {
                    0
                } else {
                    (v as u32 * 255 / a as u32).min(255) as u8
                }
            };
            data.extend([unpremultiply(r), unpremultiply(g), unpremultiply(b), a]);
        }
        let mut enc = png::Encoder::new(std::fs::File::create(path)?, self.w as u32, self.h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&data)?;
        Ok(())
    }
}
fn font(mono: bool) -> Result<&'static Font> {
    use std::sync::OnceLock;
    static MONO: OnceLock<Option<Font>> = OnceLock::new();
    static FACE: OnceLock<Option<Font>> = OnceLock::new();
    let slot = if mono { &MONO } else { &FACE };
    slot.get_or_init(|| load_font(mono).ok())
        .as_ref()
        .ok_or("No supported system font is available".into())
}

fn load_font(mono: bool) -> Result<Font> {
    #[cfg(target_os = "macos")]
    let (root, options) = (
        PathBuf::from("/System/Library/Fonts"),
        if mono {
            ["SFNSMono.ttf", "Menlo.ttc"]
        } else {
            ["SFNS.ttf", "Helvetica.ttc"]
        },
    );
    #[cfg(windows)]
    let (root, options) = (
        PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()))
            .join("Fonts"),
        if mono {
            ["consola.ttf", "cour.ttf"]
        } else {
            ["segoeui.ttf", "arial.ttf"]
        },
    );
    #[cfg(not(any(target_os = "macos", windows)))]
    let (root, options) = (
        PathBuf::from("/usr/share/fonts/truetype/dejavu"),
        if mono {
            ["DejaVuSansMono.ttf"; 2]
        } else {
            ["DejaVuSans.ttf"; 2]
        },
    );
    for name in options {
        if let Ok(data) = std::fs::read(root.join(name))
            && let Ok(font) = Font::from_bytes(data, FontSettings::default())
        {
            return Ok(font);
        }
    }
    Err("No supported system font is available".into())
}
fn width(f: &Font, text: &str, size: f32) -> f32 {
    text.chars()
        .map(|ch| f.metrics(ch, size).advance_width)
        .sum()
}
fn draw(f: &Font, layer: &mut Surface, text: &str, origin: [f32; 2], size: f32, color: Rgb) {
    let px = size * layer.scale;
    let mut pen = origin[0] * layer.scale;
    let base = (origin[1] * layer.scale).round() as i32;
    for ch in text.chars() {
        if pen >= layer.w as f32 {
            break;
        }
        let (m, ink) = f.rasterize(ch, px);
        let x = pen.round() as i32 + m.xmin;
        let y = base - m.ymin - m.height as i32;
        for (i, &a) in ink.iter().enumerate() {
            if a == 0 {
                continue;
            }
            layer.put(
                (x + (i % m.width) as i32) as usize,
                (y + (i / m.width) as i32) as usize,
                color,
                a,
            )
        }
        pen += m.advance_width;
    }
}
fn wrap(f: &Font, text: &str, size: f32, max: f32) -> Vec<String> {
    let mut rows = Vec::new();
    let mut line = String::new();
    let mut len = 0.;
    for para in text.lines() {
        for word in para.split_whitespace() {
            let space = f.metrics(' ', size).advance_width;
            if !line.is_empty() {
                if len + space + width(f, word, size) > max {
                    rows.push(std::mem::take(&mut line));
                    len = 0.;
                } else {
                    line.push(' ');
                    len += space;
                }
            }
            for ch in word.chars().filter(|c| !c.is_control()) {
                let advance = f.metrics(ch, size).advance_width;
                if len + advance > max {
                    rows.push(std::mem::take(&mut line));
                    len = 0.
                }
                line.push(ch);
                len += advance;
            }
        }
        rows.push(std::mem::take(&mut line));
        len = 0.;
    }
    rows
}

// The spoken cursor and the renderer share the same font, wrap rules
// and row count. Never advance past undisplayed text, even for a long
// unbroken string or a narrow paragraph with many hard line breaks.
struct Body {
    width: f32,
    size: f32,
    pitch: f32,
    limit: usize,
}
fn body_style(card: Card) -> Body {
    match card {
        Card::Terminal => Body {
            width: 414.,
            size: 13.,
            pitch: 19.,
            limit: 10,
        },
        Card::Approval => Body {
            width: 414.,
            size: 16.,
            pitch: 22.,
            limit: 8,
        },
        Card::Caption => Body {
            width: 378.,
            size: 16.,
            pitch: 22.,
            limit: 8,
        },
        _ => Body {
            width: 362.,
            size: 16.,
            pitch: 22.,
            limit: 8,
        },
    }
}

pub(crate) fn page_bytes(card: Card, text: &str, cap: usize) -> usize {
    let Body {
        width, size, limit, ..
    } = body_style(card);
    let mut end = text.floor_char_boundary(cap.min(text.len()));
    if let Ok(f) = font(card == Card::Terminal) {
        let fits = |end| wrap(f, &text[..end], size, width - 44.).len() <= limit;
        if !fits(end) {
            let (mut low, mut high) = (0, end);
            while low + 1 < high {
                let guess = text.floor_char_boundary((low + high) / 2);
                if guess == low {
                    break;
                }
                if fits(guess) {
                    low = guess
                } else {
                    high = guess
                }
            }
            end = low;
        }
    }
    if end < text.len()
        && !text[end..].starts_with(char::is_whitespace)
        && let Some((i, ch)) = text[..end]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
        && i > end / 2
    {
        end = i + ch.len_utf8();
    }
    end.max(text.chars().next().map_or(0, char::len_utf8))
}

pub struct Painter {
    orb: Orb,
    face: &'static Font,
    mono: &'static Font,
    frame: Surface,
    panel: Option<Surface>,
    key: Option<(Reply, u8, u32)>,
    revision: u64,
}
impl Painter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            orb: Orb::default(),
            face: font(false)?,
            mono: font(true)?,
            frame: Surface::default(),
            panel: None,
            key: None,
            revision: 0,
        })
    }
    pub fn compose(
        &mut self,
        state: State,
        elapsed: f32,
        scale: f32,
        profile: &Profile,
        reply: Option<&Reply>,
    ) -> &Surface {
        let scale = scale.clamp(1., 3.);
        let reply = reply.filter(|r| !r.text.is_empty());
        let n = (profile.size as f32 * scale).round() as usize;
        let mut changed = false;
        if let Some(r) = reply {
            if !self
                .key
                .as_ref()
                .is_some_and(|(cached, volume, old_scale)| {
                    cached == r && *volume == profile.volume && *old_scale == scale.to_bits()
                })
            {
                self.panel = Some(self.card(r, scale, profile));
                changed = true;
                self.key = Some((r.clone(), profile.volume, scale.to_bits()));
            }
        } else {
            changed = self.panel.is_some();
            self.key = None;
            self.panel = None;
        }
        let w = n.max(self.panel.as_ref().map_or(0, |p| p.w));
        let panel_h = self.panel.as_ref().map_or(0, |p| p.h);
        if self.frame.w != w
            || self.frame.h != n + panel_h
            || self.frame.scale != scale
            || self.frame.stationary != panel_h
        {
            self.frame = Surface::new(w, n + panel_h, scale);
            self.frame.stationary = panel_h;
            changed = true;
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
            self.frame.revision = self.revision;
            if let Some(p) = self.panel.as_ref() {
                if p.w < w {
                    self.frame.pixels[..panel_h * w].fill([0; 4])
                }
                self.frame.blit(&p.pixels, p.w, (w - p.w) / 2, 0);
            }
        }
        self.orb.update(state, elapsed);
        self.frame
            .blit(self.orb.frame(n, state.muted), n, (w - n) / 2, panel_h);
        if !state.speaking && !state.stopped {
            let hint = if state.error {
                "Error"
            } else if state.preparing {
                "Preparing"
            } else if state.muted {
                "Muted"
            } else if state.mic > 0.05 {
                "Listening"
            } else if state.thinking {
                if state.dictating {
                    "Typing"
                } else {
                    "Thinking"
                }
            } else {
                ""
            };
            if !hint.is_empty() {
                let size = 13.;
                let origin = [
                    (w as f32 / scale - width(self.face, hint, size)) / 2.,
                    (panel_h as f32 + n as f32 / 2.) / scale + 4.5,
                ];
                draw(
                    self.face,
                    &mut self.frame,
                    hint,
                    origin,
                    size,
                    [80, 96, 116],
                );
            }
        }
        if let Some(label) = state.hosted {
            // Inside the orb square so the badge survives panel dismissal
            // and uses the same coordinate space on both platforms.
            let size = 11.5;
            let span = width(self.face, label, size) + 32.;
            let x = (w as f32 / scale - span) / 2.;
            let y = (panel_h + n) as f32 / scale - 24.;
            self.frame
                .rect([x, y, span, 21.], 10.5, [85, 133, 164], 235);
            self.frame
                .rect([x + 1., y + 1., span - 2., 19.], 9.5, [13, 20, 32], 247);
            self.frame.rect([x + 9., y + 7., 7., 7.], 3.5, ICE, 255);
            draw(
                self.face,
                &mut self.frame,
                label,
                [x + 21., y + 14.6],
                size,
                WHITE,
            );
        }
        &self.frame
    }

    fn card(&self, r: &Reply, scale: f32, p: &Profile) -> Surface {
        use Card::*;
        if let Some(surface) = self.panel(r, scale) {
            return surface;
        }
        let terminal = r.card == Terminal;
        let review = r.card == Approval;
        let face = if terminal { self.mono } else { self.face };
        let Body {
            width: max_width,
            size: body_size,
            pitch,
            limit,
        } = body_style(r.card);
        let (body, action) = if review {
            r.text
                .rsplit_once("\nSay ")
                .map(|(body, prompt)| (body, Some(format!("Say {prompt}"))))
                .unwrap_or((&r.text, None))
        } else {
            (r.text.as_str(), None)
        };
        let compact = r.card == Caption && !matches!(r.view, View::Page { .. });
        let w = if compact {
            (width(face, body, body_size) + 44.).clamp(122., max_width)
        } else {
            max_width
        };
        let mut rows = wrap(face, body, body_size, w - 44.);
        let more = rows.len() > limit;
        if more {
            rows.truncate(limit);
            if let Some(last) = rows.last_mut() {
                while width(face, last, body_size) > w - 64. {
                    last.pop();
                }
                last.push('…');
            }
        }
        let meter = r.card == Volume;
        let hint = if let Some(a) = action {
            a
        } else if let View::Page { number, more } = r.view {
            match (number, more) {
                (1, _) => "Page 1  ·  Say “Read more”".into(),
                (_, true) => format!("Page {number}  ·  “Read more” or “Previous page”"),
                (_, false) => format!("Page {number}  ·  Say “Previous page” to go back"),
            }
        } else if more {
            "Say “Read more”".to_string()
        } else {
            match r.card {
                Welcome => "You can interrupt me anytime",
                Terminal => "Ask about the output or what went wrong",
                Voice => "You can adjust my voice as we talk",
                Memory => "Ask what I remember about a topic",
                Models => "Choose a model for chat or for agents",
                Conversation => "You can pick up an earlier conversation",
                Task => "Ask what finished or what still needs you",
                Skill => "Ask about your saved skills",
                Cloud => "You can switch back to local processing",
                Note => "Ask about a file in this project",
                Settings => "Tell me what you’d like to change",
                Privacy | Credential => "You can keep working locally",
                _ => "",
            }
            .to_string()
        };
        let offset = if compact { 16. } else { 48. };
        let mut h = offset + rows.len() as f32 * pitch + 14.;
        if meter {
            h += 30.
        }
        if !hint.is_empty() {
            h += 38.
        }
        let mut surface = Surface::new(
            (w * scale).round() as usize,
            (h * scale).round() as usize,
            scale,
        );
        let paper = &mut surface;
        paper.rect([0., 0., w, h], 20., [101, 127, 158], 164);
        paper.rect([1., 1., w - 2., h - 2.], 19., [13, 20, 32], 246);
        let accent = match r.card {
            Approval => AMBER,
            Error => [255, 161, 159],
            Conversation | Memory | Note | Skill => [143, 246, 202],
            Task => [180, 168, 255],
            _ => ICE,
        };
        if !compact {
            if terminal {
                draw(self.mono, paper, ">_", [19., 29.], 14., accent)
            } else {
                for (i, length) in [6., 12., 18., 10., 5.].into_iter().enumerate() {
                    paper.rect(
                        [20. + i as f32 * 3.5, 24. - length / 2., 2.2, length],
                        1.1,
                        accent,
                        255,
                    );
                }
            }
            draw(self.face, paper, r.card.title(), [44., 29.], 14., accent);
            if review && !hint.is_empty() {
                let detail = if let View::Page { number, .. } = r.view {
                    format!("Page {number}  ·  30 seconds")
                } else {
                    "30 seconds".into()
                };
                let label = &detail;
                draw(
                    self.face,
                    paper,
                    label,
                    [w - width(self.face, label, 12.) - 21., 29.],
                    12.,
                    DIM,
                )
            }
        }
        for (i, row) in rows.iter().enumerate() {
            draw(
                face,
                paper,
                row,
                [21., offset + body_size - 1. + pitch * i as f32],
                body_size,
                WHITE,
            );
        }
        if meter {
            paper.rect([22., h - 30., w - 44., 5.], 2.5, [61, 78, 99], 255);
            let filled = (w - 44.) * p.volume as f32 / 100.;
            paper.rect([22., h - 30., filled, 5.], 2.5, ICE, 255);
            paper.rect([16. + filled, h - 34., 13., 13.], 6.5, WHITE, 255);
        }
        if !hint.is_empty() {
            paper.rect([20., h - 46., w - 40., 1.], 0., [81, 106, 138], 110);
            draw(
                self.face,
                paper,
                &hint,
                [21., h - 17.],
                if review { 14. } else { 13. },
                if review { accent } else { DIM },
            );
        }
        surface
    }
}

fn sample_voice_report() -> View {
    use std::time::Duration as D;
    View::VoiceReport {
        name_required: true,
        report: crate::voice::VoiceReport {
            no_name: 2,
            elsewhere: 1,
            blank: 0,
            lost: 0,
            warnings: Default::default(),
            latest: Some(crate::voice::health::Latency {
                total: D::from_millis(927),
                endpoint: D::from_millis(680),
                queue: D::from_millis(9),
                recognition: D::from_millis(210),
                routing: D::from_millis(12),
                handoff: D::from_millis(16),
                reused: false,
            }),
        },
    }
}

pub fn preview(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut painter = Painter::new()?;
    let p = Profile::default();
    for (name, card, text) in [
        (
            "welcome",
            Card::Welcome,
            "You’re set up on this computer. Ask a question or tell me what you’d like to do.",
        ),
        (
            "approval",
            Card::Approval,
            "Task 2. Run cargo test --locked in terminal 1 at the workspace root? Project code will have your account's access.\nSay confirm silver blue, or cancel.",
        ),
        ("volume", Card::Volume, "Volume 72 percent."),
        ("settings", Card::Settings, "Voice settings"),
        ("voice-timing", Card::Voice, "Voice diagnostics"),
        ("providers", Card::Credential, "Connect an account"),
        ("cloud", Card::Cloud, "Cloud models"),
        ("skills", Card::Skill, "Saved skills"),
        ("question", Card::Task, "Which files should I review first?"),
        (
            "success",
            Card::Task,
            "Task 3 finished. Count the project files\nI found 18 files in the project folder.",
        ),
        (
            "failure",
            Card::Task,
            "Task 4 failed. Review the test output\nI couldn’t find the test output in this folder.",
        ),
        ("plan", Card::Task, "Project plan"),
        ("skill-input", Card::Skill, "Which file should I read?"),
        ("voices", Card::Voice, "Voices"),
        (
            "models",
            Card::Models,
            "1. Built-in Qwen3 0.6B  ·  523 MB\n2. Qwen3 1.7B  ·  1.4 GB\n3. Qwen3 8B  ·  5.2 GB\nSay “Use agent model 2”.",
        ),
        (
            "memory",
            Card::Conversation,
            "Conversation 1  ·  4 of 16 turns\nMnemosyne for chats and saves\nSay “short context”, “standard context” or “extended context”.",
        ),
        (
            "terminal",
            Card::Terminal,
            "Terminal 1\nsrc/\nCargo.toml\nCargo.lock\nREADME.md",
        ),
        (
            "voice-preferences",
            Card::Memory,
            "Captain. Every local answer. Short answers.",
        ),
        ("controls", Card::Desktop, "Review · Calendar"),
        ("fields", Card::Desktop, "Text fields"),
        ("page-controls", Card::Browser, "Page controls"),
        (
            "folders",
            Card::Project,
            "Use folder one or open folder one",
        ),
        ("process", Card::Terminal, "Task 4 running in terminal 1."),
        ("answer", Card::Caption, "The last test passed."),
        (
            "tasks",
            Card::Task,
            "Task 2. Searching for the release notes.\nTask 1. Finished checking the build.",
        ),
    ] {
        let mut r = Reply::new(card, text);
        use crate::{harness::ModelRow, models::Selection};
        r.view = match card {
            Card::Browser if name == "page-controls" => View::WebControls {
                position: 1,
                page: crate::harness::FolderPage {
                    title: "Page controls",
                    location: "example.org".into(),
                    first: 5,
                    total: 6,
                    names: vec![
                        "Link · Release notes".into(),
                        "Search field · Find a book".into(),
                        "Checkbox · Notify me · Checked".into(),
                        "Button · Save · Disabled".into(),
                    ],
                    hint: "Say “Read page control 5” or “Open this page in my browser”".into(),
                },
            },
            Card::Project => View::Folders(crate::harness::FolderPage {
                title: "Folders",
                location: "Documents".into(),
                first: 1,
                total: 3,
                names: vec![
                    "Demo".into(),
                    "Release notes".into(),
                    "Voice experiments".into(),
                ],
                hint: "Say “Open folder 1” or “Use folder 1”".into(),
            }),
            Card::Task if name == "plan" => {
                use crate::{
                    harness::{TaskPage, TaskRow},
                    store::Status,
                };
                let rows = [
                    (
                        2,
                        "High",
                        "Check the Windows release",
                        "Task 9 · Finished",
                        Status::Running,
                    ),
                    (
                        4,
                        "High",
                        "Summarize this week's changes",
                        "Pending",
                        Status::Paused,
                    ),
                    (
                        3,
                        "Medium",
                        "Organize the sample files",
                        "Pending",
                        Status::Paused,
                    ),
                    (
                        1,
                        "Medium",
                        "Review the voice commands",
                        "Completed",
                        Status::Finished,
                    ),
                ]
                .into_iter()
                .map(|(id, role, goal, state, status)| TaskRow {
                    id,
                    role,
                    parent: None,
                    goal: goal.into(),
                    state: state.into(),
                    status,
                })
                .collect();
                View::Plan {
                    page: TaskPage {
                        title: "Project plan",
                        first: 1,
                        total: 4,
                        rows,
                    },
                    filter: None,
                }
            }
            Card::Task if matches!(name, "success" | "failure") => View::Outcome {
                task: if name == "success" { 3 } else { 4 },
                run: 1,
                success: name == "success",
                more: false,
                goal: if name == "success" {
                    "Count the project files"
                } else {
                    "Review the test output"
                }
                .into(),
            },
            Card::Task if name == "question" => View::Question {
                label: "Task 3".into(),
                goal: Some("Review the project before release".into()),
                text: "Which files should I review first?".into(),
                choices: vec!["Recent changes".into(), "All files in this project".into()],
                hint: "Say “Option two”, “Answer with …” or “Cancel”",
            },
            Card::Task => {
                use crate::{
                    harness::{TaskPage, TaskRow},
                    store::Status,
                };
                View::Tasks(TaskPage {
                    title: "Tasks",
                    first: 1,
                    total: 3,
                    rows: vec![
                        TaskRow {
                            id: 12,
                            role: "Agent",
                            parent: None,
                            goal: "Check the release build".into(),
                            state: "Waiting for task 14".into(),
                            status: Status::Waiting,
                        },
                        TaskRow {
                            id: 14,
                            role: "Terminal",
                            parent: Some(12),
                            goal: "cargo test --locked".into(),
                            state: "Running".into(),
                            status: Status::Running,
                        },
                        TaskRow {
                            id: 13,
                            role: "Agent",
                            parent: None,
                            goal: "Find the release notes".into(),
                            state: "Finished".into(),
                            status: Status::Finished,
                        },
                    ],
                })
            }
            Card::Desktop if name == "fields" => View::Controls(crate::desktop::Controls {
                fields: true,
                window: "New event".into(),
                first: 1,
                total: 3,
                labels: ["Title", "Location", "Notes"].map(str::to_owned).to_vec(),
            }),
            Card::Desktop => View::Controls(crate::desktop::Controls {
                fields: false,
                window: "Calendar — December".into(),
                first: 1,
                total: 9,
                labels: ["Back", "Today", "Add event", "Share calendar"]
                    .map(str::to_owned)
                    .to_vec(),
            }),
            Card::Terminal if text.starts_with("Task ") => View::Process {
                console: false,
                accepts_input: false,
                task: 4,
                terminal: 1,
                seconds: 12,
                program: "cargo test --locked".into(),
                folder: "Workspace/calendar".into(),
                lines: [
                    "running 6 tests",
                    "test dates::leap_year ... ok",
                    "test events::weekly ... ok",
                    "test zones::winter ... ok",
                    "test zones::summer ...",
                ]
                .map(str::to_owned)
                .to_vec(),
            },
            Card::Models => {
                let mut sample = p.clone();
                sample.agent_model = Selection::Installed {
                    tag: "1.7b".into(),
                    sha256: "example".into(),
                };
                View::Models {
                    items: vec![
                        ModelRow::new(1, &sample.chat_model, "523 MB".into(), &sample),
                        ModelRow::new(2, &sample.agent_model, "1.4 GB".into(), &sample),
                        ModelRow::new(
                            3,
                            &Selection::Installed {
                                tag: "8b".into(),
                                sha256: "example".into(),
                            },
                            "5.2 GB".into(),
                            &sample,
                        ),
                    ],
                    total: 3,
                }
            }
            Card::Credential => View::Facts {
                rows: vec![
                    ("Available", "OpenAI · OpenRouter".into()),
                    ("Connected", "None".into()),
                    ("Key storage", "This session".into()),
                ],
                hint: "Say “Connect OpenAI” or “Connect OpenRouter”. Never say a key aloud.",
            },
            Card::Cloud => View::Facts {
                rows: vec![
                    ("Connected", "OpenRouter".into()),
                    ("Chat", "OpenRouter · demo/quick".into()),
                    ("Agents", "Local · Built-in Qwen3 0.6B".into()),
                ],
                hint: "Connections last until quit. Say “Use local” to disconnect.",
            },
            Card::Skill if name == "skill-input" => View::skill_input(
                "reader",
                1,
                "File name",
                "Say “Use file report dot text” or “Cancel”",
            ),
            Card::Skill => View::Facts {
                rows: vec![
                    ("One", "inventory · v2".into()),
                    ("Two", "reading list · v1".into()),
                    ("Three", "project summary · v3".into()),
                ],
                hint: "Say “Read saved skill” or “Use saved skill” with a number.",
            },
            Card::Voice if name == "voice-timing" => sample_voice_report(),
            Card::Voice => View::voices(&p, Some(1)),
            Card::Settings => View::settings(&p),
            Card::Memory => {
                View::voice_preferences("Captain".into(), "Every local answer", "Short")
            }
            Card::Conversation => View::Context {
                active: 1,
                usage: crate::brain::window::Usage {
                    tokens: 1168,
                    capacity: 2048,
                    reserved: 112,
                    recent: 8,
                    excerpts: 2,
                    reused: 864,
                    ..Default::default()
                },
                memory: "Mnemosyne for chats and saves".into(),
                focus: String::new(),
            },
            _ => View::Standard,
        };
        let state = State {
            working: card == Card::Task,
            hosted: (card == Card::Cloud).then_some("Cloud chat"),
            ..Default::default()
        };
        painter
            .compose(state, 0.8, 2., &p, Some(&r))
            .write(&dir.join(format!("{name}.png")))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stationary_band_and_orb_match_combined_surface_on_every_transition() -> Result<()> {
        let mut painter = Painter::new()?;
        let mut p = Profile::default();
        let mut scratch = Vec::new();
        let mut revision = 0;
        for (size, scale, text) in [
            (210, 2., "Hello"),
            (211, 1.25, "Hello"),
            (141, 1., ""),
            (211, 1., "A taller\ncard\nwith three rows"),
            (320, 1.5, "Tiny"),
            (320, 1.5, "Next"),
        ] {
            p.size = size;
            let r = Reply::new(Card::Caption, text);
            let mut top = vec![];
            for frame in 0..4 {
                let s = painter.compose(State::default(), 0.05, scale, &p, Some(&r));
                if frame == 0 {
                    assert_ne!(revision, s.revision);
                    revision = s.revision;
                    top.extend_from_slice(&s.pixels[..s.w * s.stationary]);
                } else {
                    assert_eq!(revision, s.revision);
                    assert_eq!(top, s.pixels[..s.w * s.stationary]);
                }
                let n = (size as f32 * scale).round() as usize;
                assert_eq!(s.stationary, s.h - n);
                let crop = s.orb_square(&mut scratch);
                assert_eq!(crop.len(), n * n);
                let mut result = Surface::new(s.w, s.h, scale);
                result.pixels[..top.len()].copy_from_slice(&top);
                result.blit(crop, n, (s.w - n) / 2, s.stationary);
                assert!(s.pixels == result.pixels);
            }
        }
        Ok(())
    }
    #[test]
    fn mixed_scale_and_long_content_stay_bounded() {
        let mut painter = Painter::new().unwrap();
        let p = Profile::default();
        let mut reply = Reply::new(Card::Terminal, "π日😀.foo/".repeat(145));
        for scale in [1., 1.25, 1.5, 2., 3.] {
            let frame = painter.compose(State::default(), 0.1, scale, &p, Some(&reply));
            assert_eq!(frame.pixels.len(), frame.w * frame.h);
            assert!(frame.h <= (540. * scale) as usize);
            assert!(
                frame
                    .pixels
                    .iter()
                    .all(|p| p[..3].iter().all(|v| *v <= p[3]))
            );
            reply.card = Card::Caption;
            let frame = painter.compose(State::default(), 0.1, scale, &p, None);
            assert_eq!(frame.w, frame.h);
        }
    }
}
